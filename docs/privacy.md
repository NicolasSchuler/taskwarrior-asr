# Privacy and your data

See where your words and tasks go, and which copies stay on this computer, before you share a recording, a repository or a project brief.

[Servers](#what-leaves-your-machine) · [Coding agents](#coding-agents) · [Git](#files-written-into-your-repository) · [Local storage](#what-is-stored-on-your-machine) · [Delete data](#delete-your-data)

## What leaves your machine

To send nothing to a speech or language model server, use [direct commands](daily-use.md#quick-commands-no-ai-needed) such as `add`, `note`, `done` and `today`. `taskvoice context` also works locally. What you do with its output matters.

[`taskvoice try`](getting-started.md#take-the-tour) sends nothing. It works on practice tasks in a folder of its own in the system's temporary directory, never reads your config, tasks or `TASKVOICE_*` settings, and deletes the folder when the tour ends.

For captures, taskvoice connects to the [servers you configure](connect-servers.md). It blocks cross-host redirects and has no built-in telemetry or update check. A server on this computer can still forward requests, so check its settings and the provider’s retention policy. Taskwarrior sync, [coding agents](#coding-agents) and notifications are separate ways data can travel.

> **Project scope matters.** A capture can send project and tag names from your whole Taskwarrior database. With no active project, it can also include open tasks across projects. Check [project selection](projects.md#how-the-project-is-chosen) before capturing.

| When | Sent to | What is sent |
| --- | --- | --- |
| Voice capture (`taskvoice`, `record`, the hotkey, a recording opened from the inbox) and a spoken `ask` question | Speech server | The recording (a WAV `--file` converted to 16 kHz mono) and its file name (such as `audio.wav` or the `--file` name), the model name, the language hint if you set one, and your vocabulary as a spelling hint |
| `taskvoice import DIR` | Speech server | Each new recording in the folder as it is, with its file name, the model name, the language hint if you set one, and the vocabulary from your config and remembered spellings (never a repository's). The words go to the language model only when you open the capture in `taskvoice inbox` |
| A meeting recording or meeting audio file | Speech server | The audio (live recordings and WAV files in chunks) and chunk/file name, with your vocabulary, the attendee names and the end of the previous chunk's transcript as hints. With [`--system-audio`](meetings.md#record-what-the-computer-plays) (off unless you pass it), the audio also holds what the computer played, such as the other people in a call. With [speaker labels](meetings.md#speakers) on (off by default), also the request to tell speakers apart; `diarized_json` sends no vocabulary/attendee prompt, and `diarize` sends neither language nor prompt hints |
| Voice or typed capture, including the hotkey, and opening a capture in the inbox whose words are not sorted into tasks yet | Language model | Text, date, time, a short calendar, project, finding and repository tags, the repository's `language` if set, vocabulary, instructions, project and tag names, and relevant open tasks (ID, description, due date) |
| `ask` | Language model | The question, plus a selection of open tasks, recently completed tasks and findings, with their annotations, up to `ask.context_chars` characters: the most urgent open tasks, then those matching the question's keywords, then the rest while there is room |
| `ask` with `llm.embedding_model` set (off by default), when not everything fits in `ask.context_chars` | Language model server's `/embeddings` | The question and, unless already cached, the description and annotations of every open task, recently completed task and finding in scope, up to a [limit](#current-limits), with the embedding model's name. See [Search by meaning](daily-use.md#search-by-meaning) |
| `taskvoice harvest`, run by a coding agent's session-end hook, only with `agents.harvest_sessions = true` in your own config (off by default) | Language model | The newest messages you and the agent wrote in that session, up to `agents.harvest_max_chars` characters (12,000 by default), without tool calls, tool output, the agent's reasoning or context the agent inserted, and with known forms of keys and passwords replaced (the list of forms is not complete: a password written in ordinary prose, for example, is sent as written); with the same task snapshot, repository text and instructions a capture sends. See [Keep what a session found](coding-agents.md#keep-what-a-session-found) |
| `digest --summarize` | Language model | Descriptions of recently completed tasks and findings, a few counts and the project name |
| A meeting summary (`meeting`, `meeting reprocess`) | Language model | The full transcript (with `Speaker N` labels when the server told speakers apart), the title, attendee names and bookmarks, your instructions, and the same kind of task snapshot a capture sends |
| `taskvoice doctor` | Both | A short silent recording and a tiny test prompt, with your configured models; with `llm.embedding_model` set, also the words "taskvoice doctor" to `/embeddings` |
| `taskvoice init` | Both | When it asks for a server: a bare `GET /v1/models` to a few known ports on this computer (`127.0.0.1`), without a key. For each server you choose: the test `doctor` sends (a short silence or a one-line test prompt, with the model and the key you chose). A server on this computer is tested at once, any other only after you agree |
| While you record a capture or a spoken `ask` question, including with the hotkey, and while a `--file` is transcribed | Both (only the language model server for `--file`) | A bare `GET <base_url>/models`, repeated during long recordings, so the connection is open when the recording ends. It carries neither your API key, nor a user name, password or query written into `base_url`, nor anything you said, and the reply is ignored. Servers on this computer (`localhost`, `127.0.0.1`) and `asr.command` are skipped. The server learns that you started recording, even if you discard it |

With `asr.command` set, recordings go to that program on your computer instead of the speech server. Fields you add to `[asr.extra_fields]` or `[llm.extra_body]` go with every request to that server, and `asr.send_prompt = false` leaves the vocabulary hint out. See [Server options without a setting](connect-servers.md#server-options-without-a-setting).

The programs taskvoice runs for you (Taskwarrior and its hooks, Git, `asr.command`, your editor, the clipboard and notification programs, the agent commands `install --apply` runs and `behavior.on_event`) get your environment without taskvoice's own `TASKVOICE_*` variables, so a key or a capture's instructions set that way stay with taskvoice.

With `audio.stop_after_silence_secs` set (off by default), a recording also ends after that many seconds of quiet following speech. taskvoice decides this on your computer from the loudness of the input alone; nothing extra is recorded or sent, but a long pause can end a capture before you meant to.

Your vocabulary includes the spellings you [remembered](capture.md#remember-corrected-spellings) with `taskvoice spellings add` for the capture's project, not the words they were heard as. Review only offers to remember a spelling you corrected (you press <kbd>m</kbd>), and `behavior.remember_spellings = false` stops sending them.

The clipboard is read only when you pass [`--clipboard`](capture.md#attach-the-clipboard) to a capture. Its text is shown in Review and saved as an annotation on the new tasks. The capture never sends it to a server, but `ask` sends task annotations, so a later question can include it.

Vocabulary and instructions from a repository's `.taskvoice.toml` are sent only after you approve that text. Until then, captures leave them out and say so. See [Approve text for your models](projects.md#approve-text-for-your-models).

Opening a waiting capture whose items are already proposed contacts no server. Direct task commands, `triage`, `findings`, `status`, `standup`, `context`, `undo`, `perf`, plain `digest`, listing or discarding captures in the inbox, listing, showing, sharing or deleting meetings, `install` and the MCP server send nothing to your servers.

### Other people's voices

A meeting records the people in the room through your microphone. With `meeting --system-audio`, it also records what the computer plays: everyone else in a call, a video, a notification sound. That sound goes into the chunks, the transcript, the summary and the note like your own words. It is off unless you pass the flag, for one meeting at a time, and taskvoice reminds you before it starts to tell the others and record only with their consent. Recording people without it can be against the law where you or they are.

### Current limits

These limits can change between versions.

| Request | Maximum context |
| --- | --- |
| Capture | 15 open tasks, 25 project names, 30 tag names and a 14-day calendar |
| Meeting summary | 25 open tasks, with the same project and tag limits |
| `ask` | 16,000 characters of task data (`ask.context_chars`), and at most 120 open tasks, 40 tasks completed in the last 30 days and 100 findings |
| `ask` with `llm.embedding_model` | The text of 256 tasks and findings that are not cached yet, per question |
| `digest --summarize` | 40 completed tasks and 40 findings |
| `doctor` audio check | One second of silence |
| Undo history (`history.jsonl`) | The newest 2,000 saved batches |

## Coding agents

A [session-end hook](coding-agents.md#keep-what-a-session-found) that runs `taskvoice harvest` reads the agent's own transcript of the session and, only once you allow it, sends its end to your language model (see the table above). What it proposes waits in the inbox, which keeps only a label such as "Claude Code session" and the proposals, never the conversation; `worker.log` notes what it did without either.

`taskvoice mcp` communicates with the client that launched it over standard input and output. It never records audio or contacts your model servers. A connected client sees everything its tool calls, prompts, resources and completions return and may send this information to a cloud provider.

- task descriptions, projects, tags, dates and priorities
- annotations, including `transcript:` annotations with your raw words and `git:` annotations with branch and commit
- findings
- the task counts of every project
- meeting summaries, decisions and attendee names, and full meeting transcripts when the agent asks for them

Pinning a project with `-p` sets a default. An agent can still read any project. `taskvoice mcp --lock-project NAME` confines it to one project, and `--read-only` stops it from changing anything; see [limit what an agent can do](coding-agents.md#limit-what-an-agent-can-do). For a smaller, one-time brief, inspect `taskvoice context --no-findings` and share only the lines you choose. See [coding agents](coding-agents.md).

## Files written into your repository

Check these two [repository settings](projects.md#per-repository-settings) before you commit files. Neither writes anything until you [approve the repository's settings](projects.md#approve-text-for-your-models) with `taskvoice trust`, so a repository you clone cannot make taskvoice copy your tasks or transcripts into it.

- `sync_markdown` writes a brief with ready tasks and recent findings. It may include annotations with your original words, and the clipboard text you attached with `--clipboard`. Changes through MCP can update the file. Undo refreshes only the current directory’s file.
- `meetings_dir` stores summaries with full transcripts.

To pass a meeting's notes on, use [`meeting share`](meetings.md#share-a-meeting) instead of the note itself: its copy leaves out the transcript, bookmarks, meeting ID, warnings and task numbers unless you ask for them, and shows your home folder as `~`. It only prints or writes a local file.

New files follow your process umask. Replacing an existing file preserves its Unix permission bits. For example, if both paths are under `.taskvoice/`, add this line to the repository’s `.gitignore` before staging the files.

```text
.taskvoice/
```

Check `git status`. Ignoring a file does not remove a tracked copy or erase earlier commits.

## Diagnostics

When a server fails, the message names its address, the status and a short reason. It leaves out the server’s own reply, which may repeat keys, task content or transcripts. The receipts, editor drafts, meeting notes and saved captures below can still contain that information.

## Notifications

Notifications say what kind of change was saved, its task number and the project, for example `taskvoice · saved 2 (paper)` with `1 new task (#42) · 1 done (#7)`. They never show task descriptions, your words or a message from Taskwarrior or one of its hooks (which can name a task): a refused change says only that Taskwarrior refused it and how many items wait in `taskvoice inbox`. When a command in an [overlay](integrations.md#kitty-overlay) fails, the notification names at most a status code, model, program or config file; any other error, such as `done` finding only a near match, says just that the command failed and the terminal shows why. A meeting's notification names it by its ID, never by its attendees or note file, and by its title only with the setting below.

Set `behavior.notify_task_text = true` to see the descriptions, the meeting's title and Taskwarrior's reason for a refused change, with your spoken words cut out of that reason. Your system may keep a history of these messages, and on a shared screen others can read them. `add`, `note` and `done` always show task numbers only.

Use `--no-notify` for one run or set `behavior.notify = false` in [your config](configuration.md). See [when notifications appear](integrations.md#desktop-notifications).

## Your event command

`behavior.on_event` runs a command you chose ([details](integrations.md#show-the-recording-in-a-status-bar)). taskvoice reads it only from your own config file: not from a repository's `.taskvoice.toml` and not from an environment variable, so a repository you open cannot make taskvoice run a program. `taskvoice config` shows only the program's name and how many arguments follow it. The command gets the event, the project name, a count and the source of the capture, never task text, your words, an error message, a path or a key; taskvoice removes its own `TASKVOICE_*` variables (such as a capture's instructions) from the command's environment.

## What is stored on your machine

- **Taskwarrior** stores tasks and findings. Undo history also holds copies of what changed.
- **Annotations** are stored with the task.
  - `transcript: …` can hold your words on new tasks and findings. Skipping a proposal suppresses the unedited transcript. See [transcript annotations](capture.md#transcript-annotations) for the other exceptions and how to switch them off.
  - `git: BRANCH@COMMIT` can mark findings logged inside a Git repository. `taskvoice note --global` skips it. Turn off `behavior.attach_git_context` to disable Git annotations.
  - `ref: PATH:LINE@COMMIT` marks a finding with code you named (`note --ref`, `log_finding.refs`). Only the path relative to the repository, the lines and the commit are stored, never the file's contents. Without `behavior.attach_git_context` the commit is left out.
  - `meeting: TITLE (FILE)` marks tasks from a meeting.
  - `clipboard: …` holds the clipboard text on the new tasks of a capture made with [`--clipboard`](capture.md#attach-the-clipboard). A capture that waits in `taskvoice inbox` keeps it too.
- **The config file** holds your server addresses, models, vocabulary and possibly API keys. `taskvoice init` writes it readable only by you. See [Configuration](configuration.md).
- **The state directory** defaults to `$XDG_STATE_HOME/taskvoice` or `~/.local/state/taskvoice`. `TASKVOICE_STATE_DIR` overrides both.

| In the state directory | What it holds | Cleanup |
| --- | --- | --- |
| `history.jsonl` | Undo history: each change and the earlier state of the tasks it touched | Trimmed automatically, oldest first |
| `perf.jsonl` | Timings, counts, model names and project names, never transcripts or task text. Off with `behavior.record_metrics = false` | Trimmed automatically |
| `last_repo` | Path and project of the last repository you used | Overwritten each time |
| `embeddings.bin` | Only with `llm.embedding_model` set: vectors the embedding model returned for your tasks and findings, each keyed by a SHA-256 digest of the model name and the text (not the text). Never the question | Kept small: the least recently used go first. Delete the file to clear it |
| `spellings.json` | Spellings you remembered with `taskvoice spellings add`: the spelling, what it was heard as if you said, its project and when | Never. `taskvoice spellings remove` forgets one |
| `repo_trust.json` | Your decisions about repositories' `.taskvoice.toml` settings that need approval: the file's path, a SHA-256 digest of those settings (not their text), approved or declined, and when | Never. `taskvoice trust --revoke` removes one |
| `processing/` | What you said or typed, kept while a capture runs so that a closed window or a crash does not lose it: the recording, the transcript or the typed text | Removed when you save or discard the capture. If it was interrupted, the next `taskvoice inbox` lists it, unless a write to Taskwarrior might have started ([check that by hand](undo-and-retry.md#if-a-write-might-have-succeeded)) |
| `failed/` | Captures that failed or that you kept for later: a recording, a transcript or typed text, or unsaved items (after Review with the transcript they came from), with their project, any instructions given for that capture and its `--clipboard` text | Never. Kept until you save or discard them in `taskvoice inbox` |
| `failed/*.inbox.json` | Captures queued for you in [the inbox](capture.md#review-captures-later-the-inbox), by the hotkey, `import` or `harvest`: your words, the proposed changes and the numbers of the tasks they act on, with the project and instructions, and for an import the recording's file name | Never. Kept until you save or discard them in `taskvoice inbox` |
| `imported.json` | The recordings `taskvoice import` took: file name, size, a digest of the contents (not the audio), when, and the inbox capture each became. The recordings themselves stay where they are | Never. Delete it to import every file in a folder again |
| `harvested.json` | SHA-256 digests of the conversation tails `taskvoice harvest` already sent (never the conversation text), so repeated session-end hooks do not send the same session twice | Trimmed automatically, oldest first. Delete it to allow harvesting the same session tail again |
| `failed/*.committing` and `failed/*.uncertain` | Original saved input or details of an operation whose result needs checking | Never. Left out of the inbox so that nothing is saved twice: [check them by hand](undo-and-retry.md#if-a-write-might-have-succeeded) |
| `meeting_sessions/` | Meeting records: transcript, summary, bookmarks, speaker turns and the attendee names given to them when the server told speakers apart, the tasks saved from the meeting, and chunk audio while `meeting.keep_audio` is on, if any chunk failed, or if all chunks were silent | Never. Kept until `taskvoice meeting delete` |
| `meetings/` | Meeting summaries in Markdown, including the transcript, when no other folder is configured | Never. `meeting delete --delete-markdown` removes a summary |
| `worker.log` | What the hotkey worker did: steps, counts, exit codes and paths. Never transcripts, task text, instructions, keys or Taskwarrior's own messages | Trimmed automatically |
| `tmp/` | Drafts from the Review screen's editor | Deleted after editing. A draft with a mistake is kept to be opened again and deleted automatically later |
| `paused/` | Notes from `taskvoice pause`: your text, when you paused, the repository path, branch and commit, and the started tasks' UUIDs and descriptions. Read only by `taskvoice resume` | Never. A new `pause` replaces the project's note; `resume --clear` deletes it |
| `status_cooldown/` | Timestamps for `status --cooldown`, one per project and one per recently visited folder (folder stamps older than a day are removed) | Never |
| `capture.pid` | Exists only while a hotkey recording runs: the worker's process ID, when it started, its project and folder. `capture.lock` holds the same while the recording runs, and `status` reads it | Removed when the recording ends. A leftover one is removed by the next `toggle` |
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
7. Optional: remove MCP registrations, hotkey bindings, Kitty mappings and shell snippets you added. `taskvoice install … --apply` left the previous version of each agent settings file it changed next to it as `FILE.taskvoice.bak` (`settings.json.taskvoice.bak`, for example); these copies can hold other servers' keys.
8. Optional: check separate copies in notification history, Git history, backups, synced devices and provider accounts.

Next: [Share tasks with your coding agent](coding-agents.md) · [Configuration](configuration.md) · [Undo changes and recover failed captures](undo-and-retry.md)
