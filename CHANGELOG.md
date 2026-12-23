# Changelog

This file lists the changes people notice when they upgrade taskvoice. The guides describe how everything works now; the links lead to them.

## Unreleased

## 0.2.2 (2026-12-23)

- **Linux release build fix.** Avoided a `SIGPIPE` (exit code 141) race on `ldd --version` under `set -euo pipefail` in `scripts/build-linux-release.sh` so both `x86_64` and `aarch64` Linux release artifacts build reliably.

## 0.2.1 (2026-12-23)

- **Reusable coding-agent skill.** Added `skills/taskvoice/SKILL.md` (and embedded it in the binary) covering both MCP and direct CLI workflows without needing a model server in taskvoice. Run `taskvoice install skill` to print it or `taskvoice install skill --apply` (optionally with `--to agents|project|claude|codex|gemini|agy|cursor|vscode` or `--dir DIR`) to install it ([Agent skill](docs/coding-agents.md#agent-skill)). The Claude Code plugin ships the same skill.
- **Release packaging fixes.** Fixed Linux release builds inside AlmaLinux 8 where `rustup-init` entered proxy mode when downloaded to a random `mktemp` filename, and dropped the redundant explicit `version` line from the rendered Homebrew formula so `brew audit --strict` passes in the tap.

## 0.2.0 (2026-12-23)

Files written by 0.1.1 (task history, saved captures, meeting sessions and the config file) keep working.

### You may need to do something

- **A repository's settings need your approval.** From a repository's `.taskvoice.toml`, the `instructions` and `vocabulary` (sent to your models) and `sync_markdown` and `meetings_dir` (which write files) apply only once you run `taskvoice trust` there. Until then a brief or meeting notes you already keep in a repository are no longer written. Interactive commands ask once; the others leave these settings out and say so. Changing an approved setting, or the project and `finding_tag` a brief is made from, asks again. `project` and `tags` apply as before ([Per-repository settings](docs/projects.md#per-repository-settings)).
- **A model that cannot be reached no longer turns your words into one raw task** when nobody reviews the capture (`--yes`, the hotkey). The capture is kept for `taskvoice retry` and the command exits with code 1; the hotkey sends a notification. `--allow-fallback` restores the old behavior. In Review you choose what happens ([details](docs/capture.md#when-the-llm-cannot-structure-a-capture)).
- **Exit codes.** A `--yes` capture or meeting the model could not structure exits with 1 (see above). An interactive command whose terminal closes now stops with code 1; 0.1.1 could keep running and use a whole processor core. `done` with words that do not all match a task completes nothing without asking and, in scripts, exits with 1. New flag combinations that make no sense exit with 2, such as `--clipboard` with `--yes`. An unknown `TASKVOICE_DOCTOR_SKIP_MIC` value no longer exits with 2: it skips the microphone check with a warning. See [Exit codes](docs/scripting.md#exit-codes).
- **Programs taskvoice runs no longer see its `TASKVOICE_*` variables:** Taskwarrior and its hooks, Git, `asr.command`, your editor, the clipboard and notification programs and the agent commands `install` runs, as `behavior.on_event` already did. A hook that read one of them needs it from elsewhere.
- **Kitty.** The suggested overlay keys are now <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>D</kbd>, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Alt</kbd>+<kbd>D</kbd> and <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>I</kbd>; the old ones covered Kitty's own paste and opacity keys. taskvoice does not edit your `kitty.conf`: `taskvoice doctor` names the lines to change.
- **MCP results are smaller.** `get_project_context` returns at most 30 ready tasks and 10 findings unless `limit` and `findings_limit` say otherwise, with total counts and `has_more` markers, and no longer includes a Markdown copy of the brief. `list_todos`, `search_findings` and `list_meetings` are capped too ([Tools](docs/coding-agents.md#tools)).
- **Notifications leave out task text.** They name the project, the kind of change and the task number, and a meeting by its ID. Set `behavior.notify_task_text = true` to see descriptions again ([why](docs/privacy.md#notifications)).

### Changed behavior

- **Keys.** In Review, <kbd>c</kbd> shows the `task` commands that will run; <kbd>d</kbd> now only says that they moved. <kbd>Esc</kbd> asks whether to discard and <kbd>y</kbd> confirms. In Today, <kbd>W</kbd> waits 30 days instead of 7, and <kbd>Enter</kbd> shows the task's notes, tags and dates. In Triage, <kbd>k</kbd> goes back one card (keep is <kbd>n</kbd> or <kbd>Enter</kbd>) and <kbd>p</kbd> cycles through H, M, L and no priority. Upper-case letters such as <kbd>D</kbd> and <kbd>X</kbd> do nothing in Today and Triage, except <kbd>W</kbd> and <kbd>G</kbd> (last task). The full table is in [Keyboard reference](docs/keys.md#changed-since-011).
- **Today and Triage use the whole terminal window** and give it back when you leave. When a capital letter does nothing there, the status line asks whether Caps Lock is on.
- **Hotkey on macOS.** `taskvoice install hotkey` now suggests <kbd>Ctrl</kbd>+<kbd>Option</kbd>+<kbd>Cmd</kbd>+<kbd>V</kbd> instead of <kbd>Cmd</kbd>+<kbd>Shift</kbd>+<kbd>V</kbd>, which browsers and editors use. A hotkey you already set up keeps working.
- **Task numbers in JSON receipts.** `items[].id` is the number the task has after the commit, as `task list` shows it next. 0.1.1 gave the number before Taskwarrior renumbered its list ([JSON output](docs/scripting.md#json-output)).
- **A `.taskvoice.toml` that is a symbolic link is ignored** with a warning, as is one that is not a regular file of at most 64 KiB.
- **A configured API key is sent alone.** With `api_key`, `api_key_env` or `TASKVOICE_*_API_KEY` set, a user name and password written into `base_url` are no longer sent with it ([Where API keys go](docs/connect-servers.md#where-api-keys-go)).
- **A model setting that looks like a key** (`sk-…`, for example) is reported when the config loads and shown as `(hidden: looks like a key)` by `config get`, `doctor`, errors, notifications and `perf.jsonl`. `taskvoice config set llm.api_key -` stores a key read from standard input, off the command line and out of your shell history ([Create or edit the file](docs/configuration.md#create-or-edit-the-file)).
- **Help is grouped.** `taskvoice --help` lists the commands under Capture, Daily work, Meetings, Setup & health and Agents & scripting. A command's `-h` shows a short summary with its own options, and `--help` adds details, examples and the global options that command uses. Every option is still accepted where it was.
- **Due dates read the same everywhere:** the day and how far away it is, such as `due:Wed Dec 23 · tomorrow`, in Today, Triage, receipts and the lists of `done` and `ask`.
- **Long rows** in `findings`, `meeting list` and `retry --list` continue under an indent instead of breaking inside a word. Piped output keeps one line per entry.
- **Colors** come from your terminal's own palette, so they follow light and dark themes.
- **New tasks are written with `task import`**, one per task, together with their notes. An `on-add` hook now sees the notes of a new task ([details](docs/undo-and-retry.md#if-a-write-might-have-succeeded)).

### New commands

- `taskvoice try` is a short tour of Review, the receipt and undo on practice tasks. It needs a terminal but no server and no `~/.taskrc`, never touches your own tasks or settings, and sends nothing ([Quick start](docs/getting-started.md#take-the-tour)).
- `taskvoice harvest`, run by a Claude Code or Codex hook when a session ends, sends the end of the conversation to your language model and queues the findings and follow-up tasks it proposes in the inbox for Review. It is off by default: turn it on with `agents.harvest_sessions` and add the hook with `taskvoice install claude-harvest` or `codex-harvest`. Known forms of keys and passwords are replaced before sending, but that list is not complete: a password written in ordinary words is sent as written ([Keep what a session found](docs/coding-agents.md#keep-what-a-session-found)).
- `taskvoice config` shows and changes settings and keeps your comments. `taskvoice trust` approves, lists and revokes repository text.
- `taskvoice inbox` reviews captures queued for later: hotkey captures with `behavior.hotkey_inbox` or `toggle --inbox`, and phone recordings from `taskvoice import FOLDER` ([the inbox](docs/capture.md#review-captures-later-the-inbox)).
- `taskvoice pause` and `resume` keep a note on where you left off in a project ([Pause and resume](docs/daily-use.md#pause-and-resume-a-project)).
- `taskvoice standup` prints a stand-up report without a model.
- `taskvoice spellings` lists and changes the spellings sent with your vocabulary; Review offers <kbd>m</kbd> to remember a corrected name ([Remember corrected spellings](docs/capture.md#remember-corrected-spellings)).
- `taskvoice completions SHELL` and `taskvoice man` print tab completion and man pages; the packages install them.

### New in existing commands

- **Review:** <kbd>Tab</kbd> changes a card's fields in place, <kbd>u</kbd> undoes the last change, <kbd>a</kbd> adds a new item to an open task it looks like, and <kbd>?</kbd> lists every key ([The Review screen](docs/capture.md#the-review-screen)).
- **Review's editor:** a draft with a mistake says what is wrong and where, and <kbd>e</kbd> opens that draft again instead of a new one ([Edit everything in your editor](docs/capture.md#edit-everything-in-your-editor)).
- **Captures:** `--dry-run` previews proposals and writes nothing; `--clipboard` attaches the clipboard to the new tasks. Relative dates in a retried capture count from when you spoke. `retry --list` shows the step that failed and a preview, and `retry --drop` shows the words before it asks.
- **The progress line** calls its last step Review, starts with `File` for an audio file, also in meetings, and leaves out what a typed text or transcript skips.
- **Today and Triage:** the same keys on both screens, notes and titles typed on the screen, <kbd>u</kbd> to undo the screen's own changes, <kbd>g</kbd> and <kbd>G</kbd> for the first and last task, a warning when you defer a task past its due date, and <kbd>?</kbd> for help ([Today](docs/keys.md#today)).
- **Hotkey:** `toggle --start` and `--stop` for push-to-talk, the recording state in `status`, and `behavior.on_event` to run your own command when a recording starts or stops ([Show the recording in a status bar](docs/integrations.md#show-the-recording-in-a-status-bar)). A press with no speech-to-text server set up or answering starts nothing and sends a notification that names `taskvoice init`.
- **`ask`** streams the answer in a terminal, shows a spoken question as it was understood above it, and `--sources` lists the tasks and findings it cites ([Check the sources of an answer](docs/daily-use.md#check-the-sources-of-an-answer)).
- **`findings`** keeps short words such as `LR` in a search and filters by `--tag`, `--since`, `--until` and `--branch`. `note --ref` points a finding to code.
- **`undo`** reports partial undos and takes `--skip-conflicts` ([Undo and retry](docs/undo-and-retry.md#preview-and-undo)). An undo that reverts nothing says `Nothing to revert`, without a tick.
- **Receipts show what Taskwarrior stored.** If a hook or another program changes a value while it is saved, the receipt shows the stored value and warns. Undo checks what it put back the same way.
- **`init`** finds servers running on this computer, offers common providers and tests the connection before saving; <kbd>Esc</kbd> goes back a step. `doctor` marks parts you have not set up as optional instead of warning, ends with next steps, still checks the rest when the config file does not load, and has `--notify` to send a test notification. It also tests `llm.embedding_model` when that is set, and no longer fails the speech-to-text row over a missing key when `asr.command` is used.
- **`install`** prints or applies setups for tmux, Zellij, WezTerm, Claude Code, Codex, Gemini CLI, Cursor, VS Code, Zed and Claude Desktop, besides Kitty, the shell, the hotkey and Antigravity. The shell setup also comes ready for fish and nushell.
- **MCP:** `taskvoice mcp --read-only` and `--lock-project NAME` limit what an agent can do ([details](docs/coding-agents.md#limit-what-an-agent-can-do)). The server speaks protocol 2026-07-28 next to the earlier versions and offers prompts, resource templates and argument completion.
- **Meetings:** `meeting share` prints a copy of a note without the transcript, bookmarks, meeting ID and task numbers ([Share a meeting](docs/meetings.md#share-a-meeting)). `meeting list` counts the items proposed and those saved. `meeting reprocess --section` asks the model again for one section and keeps the rest of the note, your edits included. The note says which actions were saved as tasks, and a decision shows the time in the recording it was made where the transcript marks it. The audio left to transcribe when a recording stops, a `--file` and a reprocess go to the server two at a time.
- **Meetings, off by default:** `--speakers` (also on `meeting reprocess`) asks the speech-to-text server to tell speakers apart, and `--system-audio` records what the computer plays together with the microphone (using PulseAudio/PipeWire monitor sources natively on Linux with ALSA fallback, and Core Audio loopback on macOS). Neither has been tried with real servers or devices yet ([Speakers](docs/meetings.md#speakers), [Record what the computer plays](docs/meetings.md#record-what-the-computer-plays)).
- **Context briefs:** `taskvoice context` accepts `--repo-only` (exit silently outside a Git repository) and `--limit N` to cap open tasks; the Claude Code `SessionStart` hook uses `--repo-only --limit 30 --findings-limit 10`.
- **Dates** may be a weekday, such as `--due friday` or `fri`: the next one, never today. The same holds for the date fields in Review and the dates coding agents send.
- **Issue links** that bugwarrior stores on tasks appear in Today, Triage, `context` and MCP.
- **Messages:** words typed as if they were a command, such as `taskvoice "send the draft tomorrow"`, are offered to `taskvoice text` in a terminal; without one they stay a usage error that names the command. `done 99` says there is no task #99 instead of reporting a failed `task` command, and an undo conflict names the task by number. `-p "My Paper"` and `-t` say when a name is saved in another form, such as `My-Paper`. Microphone failures come with a hint in words. A search in `findings` without a match names what was searched for. `init` without a terminal says that it needs one. A request timeout or sample rate too small to work is raised with a warning when the config loads; 0.1.1 raised it silently.
- **Packages:** Linux binaries run on glibc 2.28 and newer.

### New settings

All are optional; [config.example.toml](config.example.toml) lists each with its default.

| Setting | What it does |
| --- | --- |
| `asr.command` | Transcribe with a program on this computer instead of a server |
| `asr.send_prompt`, `[asr.extra_fields]`, `[llm.extra_body]` | Change what is sent to the servers |
| `llm.response_format` | Ask the server for JSON replies with `response_format` (off by default) |
| `llm.embedding_model` | Let `ask` choose tasks by meaning |
| `ask.context_chars` | How much text `ask` sends |
| `audio.stop_after_silence_secs` | End a recording after you stop speaking (off by default) |
| `behavior.hotkey_inbox` | Queue hotkey captures in the inbox instead of saving them |
| `behavior.notify_task_text` | Show task descriptions in notifications |
| `behavior.on_event` | Run a command when a recording starts or stops, or a capture is saved, fails or is queued |
| `behavior.remember_spellings` | Send the spellings you remembered with the vocabulary of their project (on by default) |
| `behavior.single_active` | Starting a task in Today or Triage stops the others |
| `meeting.asr_concurrency` | How many audio chunks of a meeting go to the speech-to-text server at once (2 by default) |
| `meeting.speakers` | Ask the speech-to-text server to tell speakers apart (off by default) |
| `meeting.system_audio_device` | Where `meeting --system-audio` records the computer's sound from |
| `ui.plain` | Always use plain output |
| `agents.harvest_sessions`, `agents.harvest_max_chars` | Let `taskvoice harvest` send the end of agent sessions to your language model (off by default), and how much of it |
| `language` in `.taskvoice.toml` | The language of the descriptions, findings and meeting notes captured in that repository |

### Fixes

- Editing a task, adding a note to it, or undoing an edit no longer alters the text. Taskwarrior's command line turned `\t` in `C:\temp` into a tab and dropped quotes around a whole title. 0.1.1 altered new tasks the same way; they are fixed too, because new tasks are now imported.
- Adding or removing a tag that starts with a digit, such as `1on1`, no longer replaces the task's title. On Taskwarrior 2.6 the same happened with any tag containing a hyphen, such as `follow-up`.
- Moving a task to a project whose name starts with a Taskwarrior field name stores that name: `end-to-end` was stored as `-to-`, and `status` as `pending`. Lists for a project named exactly like a field, such as `status`, or for a tag such as `1on1` now find their tasks. These three fixes were checked with Taskwarrior 3.6.0 and 2.6.2.
- With Taskwarrior 2.x, taskvoice no longer lets `task` create a missing `~/.taskrc` and `~/.task` without asking. It reports the missing file as with 3.x, and `taskvoice init` offers Taskwarrior's own first-run setup.
- Output piped into a program that stops reading early, such as `taskvoice completions zsh | head -1`, no longer ends with a Broken pipe error.
- Text-direction and terminal control characters in a model reply or a task title can no longer show a row reversed or change your terminal: they are neither stored nor shown, and MCP results and JSON output do not carry them. Tasks that already hold them are still found and undone as before.
- Git's files in a repository, the brief and meeting notes are read with size limits, and taskvoice no longer waits on one that is not a regular file.
- A `base_url` with a query string keeps the query after the endpoint path; requests went to the wrong path. The connection warm-up no longer carries a user name, password or query from `base_url`.
- An MCP code reference outside the repository gets the same refusal whether or not the file exists.
- `meeting reprocess` keeps a title given with `--title`; the model's title replaced it. Meetings saved by 0.1.1 do not say where their title came from, so give it again there.
- When several tasks match, `done` asks for the number of the task. It asked for the position in its list, printed next to the task numbers, so typing the number of one task could complete another.
- `undo` names each task by the number it has now. The number from the time of the change could belong to another task since. It also names the project when a change was made in another one.
- `config set`, `config unset` and `init` keep a config file that is a symbolic link (into a dotfiles folder, say) a link and change the file it points to.
- A setting name with a value typed into it, such as `llm.api_key=…`, is refused without repeating the value.
