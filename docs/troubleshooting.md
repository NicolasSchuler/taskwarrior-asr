# Troubleshooting

Start with the symptom you see and follow the steps for that command.

| What happened? | Where to start |
| --- | --- |
| A command stopped during a write | [Check for changes before retrying](#a-command-stopped-during-a-write) |
| The task is in the wrong project | [Check the repository and move it](#a-task-went-to-the-wrong-project) |
| Taskwarrior or the config file is missing | [Check setup](#setup) |
| "written by a newer taskvoice" | [Use one version](#written-by-a-newer-taskvoice) |
| A server is unreachable | [Check the connection](#cannot-connect) or [a timeout](#timeouts) |
| The provider returns 401, 403 or 404 | [Check credentials](#authentication-fails-401-or-403) or [the URL and model](#not-found-404) |
| The microphone or shortcut is silent | [Check the input](#microphone) or [the hotkey environment](#hotkey) |
| I got one task containing everything I said | [Check the language model](#every-capture-becomes-one-task-with-your-raw-words) |
| Captures take too long | [Measure each step](#slow-captures) |

## Start with doctor

For direct task commands, first try `taskvoice today --plain`. Missing speech or language servers don’t prevent those commands from working.

For voice setup, `doctor` checks the microphone locally and sends a short silent clip and a small prompt to your configured servers. It makes no task changes.

```bash
taskvoice doctor
```

- A ✓ marks a pass, ⚠ a warning, ✗ a failure and ○ a part that was not checked. Only failures set the exit code to 1.
- A server you have not set up (no `[asr]` or `[llm]` settings and no `TASKVOICE_ASR_*` or `TASKVOICE_LLM_*` variable) is optional. `doctor` still tries its built-in local address, and marks it ○ "not set up" when nothing usable answers there. The microphone is checked only when voice capture is set up. So a typed-only or agent-only setup passes.
- **Next steps** under the table lists what to do about each failure, then each warning, with the command to run where one does it. UPPERCASE words in a command, such as `ADDRESS`, stand for your own values.
- With `asr.command` set, the speech-to-text row runs your program on the silent clip; an API key variable does not matter then. With `llm.embedding_model` set, the language model row also embeds one short text with it, and warns when that fails (`ask` then matches words only).
- `--skip-mic`, `--skip-asr` and `--skip-llm` leave the microphone or that server alone. `TASKVOICE_DOCTOR_SKIP_MIC=true` also skips the microphone.
- The **Integrations** row reports Kitty overlay keys and the coding agents whose configuration registers taskvoice's MCP server: Claude Code, Codex, Gemini CLI, Antigravity, Cursor, VS Code and Claude Desktop. Nothing set up there is not a problem.
- For scripts, [`--json`](scripting.md#json-output) reports each check, whether it belongs to your setup and its next steps.

For other commands, look for `error:`, any `caused by:` lines and a `hint:` with a next step.

## Setup

### `task` not found

```text
taskwarrior binary `task` not found: …
```

1. Follow the [Taskwarrior installation steps](getting-started.md#install-taskwarrior) for your operating system.
2. If it is installed somewhere taskvoice does not look, set `TASKVOICE_TASK_BIN` to the full path of `task`. Without it, taskvoice looks on your `PATH`, then in `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin`.

### "Cannot proceed without rc file"

Taskwarrior has no `~/.taskrc` yet. Doctor reports it as `store not initialized`.

1. Run `task` once and let it create `~/.taskrc`.

### Connection refused to 127.0.0.1:8080 or 127.0.0.1:8081

```text
hint: no config file was found at PATH, so taskvoice used its built-in endpoints (local servers on 127.0.0.1) …
```

`PATH` is where taskvoice looked for the config file. No file exists there, so taskvoice is using its built-in local endpoints. The Configuration row warns about this too.

When you set up no speech-to-text server and nothing answers at `127.0.0.1:8081`, `taskvoice` and `record` say `no speech-to-text server is set up, so taskvoice did not start recording` before the microphone opens, so you don't speak for nothing. A hotkey press (`taskvoice toggle`) starts no recording either and shows a `taskvoice · not recording` notification instead; a press that stops a recording is never held up. A server you did set up is not checked first: if it is down, your recording waits for `taskvoice retry`.

- If you want to look around first, take the tour with `taskvoice try`, or save tasks as you type them with `taskvoice add`. Neither needs a server.
- If you intended to use local servers on those ports, start them.
- Otherwise, [set the addresses of your own servers](connect-servers.md). For typed captures, only the language model is required.

### A setting in your config file seems ignored

```text
⚠ key `asr.timeout_sec` (did you mean `asr.timeout_secs`?) in PATH is not a taskvoice setting and is ignored
```

1. Read the warning. It names the key it ignored, and usually suggests the setting you meant. `taskvoice doctor` shows all warnings in its Configuration row.
2. Fix the name in the config file (`taskvoice config edit`). `taskvoice config example` lists every setting.
3. If the name is right, check doctor's Configuration row for `overridden by`. A `TASKVOICE_*` environment variable may be overriding the file. See [Environment variables](configuration.md#environment-variables).

### The config file is rejected

Match the beginning of the message to the cause.

- `failed to parse config file PATH: …` means the file contains invalid TOML, or a value of the wrong type. The message names the line, the setting and what it must be, such as ``line 2, col 16: `asr.timeout_secs` must be a whole number``.
- ``invalid `KEY` in PATH: expected …`` means a value has the wrong form (the raw value is omitted so secrets are not printed).
- `failed to read config file PATH` means the file named by `--config` or `TASKVOICE_CONFIG` does not exist or cannot be read.

1. Open the file with `taskvoice config edit` and fix the syntax or value at the place the message names, or remove the key to use its default.
2. For a missing file, check the path you gave, or create the file with `taskvoice init --config PATH`, where `PATH` is the file you named.

### "refusing to … (pass --yes …)"

```text
error: refusing to structure the text: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to commit them without review)
```

[Review needs a terminal](scripting.md#running-without-a-terminal) on stdin and stderr and is disabled by `--json`. For captures, taskvoice checks before recording or contacting a server. [Meetings check later](#known-limitations).

- To review the changes, run the command in an interactive terminal without `--json`.
- Only use `--yes` if you intend to [apply the proposals automatically](capture.md#captures-without-review).

### "written by a newer taskvoice"

```text
error: undo history cannot be used by this version of taskvoice
  caused by: the newest batch in /Users/you/.local/state/taskvoice/history.jsonl was written by a newer taskvoice (format 2; this version reads up to format 1), so this version leaves it untouched
```

Two versions of taskvoice share one state directory, for example a Homebrew and a `cargo install` copy, or a hotkey that starts an older path. Undo history, saved captures, meetings and timing records carry a format version. An older taskvoice refuses what a newer one wrote instead of skipping it: it does not undo an older batch, retry an older capture or open an older meeting in its place. The record stays untouched.

1. List the installed copies, and their versions.

   ```bash
   which -a taskvoice
   taskvoice --version
   ```

2. Run the command with the newer copy, or update the older one. Point the hotkey or desktop shortcut at the same copy.

`taskvoice meeting list` names the meetings it cannot read, and `taskvoice perf` says how many timing records it left out. You can still drop a saved capture by name with `taskvoice retry NAME --drop`.

### A task went to the wrong project

1. Check where you ran the command. The project usually comes from the Git repository you are in. See [How the project is chosen](projects.md#how-the-project-is-chosen).
2. Move the task with Taskwarrior. Replace `ID` with the task's ID and `PROJECT` with the right project.

   ```bash
   task ID modify project:PROJECT
   ```

3. Next time, pass `-p PROJECT` to choose the project, or press <kbd>g</kbd> in Review to make an item global.

## Servers

In the messages below, `URL` is the server origin (`scheme://host[:port]`, without path or credentials), `MODEL` is your configured model, and other UPPER_CASE words stand for values from your setup.

### Cannot connect

```text
could not connect to ASR server at `URL`: connection refused by HOST:PORT …
```

The LLM version says `LLM server`. Other variants report a host name that cannot be resolved, or no connection in time. A refused connection and a host name that cannot be resolved are reported at once. A connection that times out or breaks off is tried up to three times, and the message then ends in `(after N attempts)`.

1. Check the host and port in `asr.base_url` or `llm.base_url`.
2. For a local server, make sure it is running.
3. For a remote server, check your network, VPN and firewall.

After a transcription failure, [look for the recording](undo-and-retry.md#retry-a-saved-capture) with `taskvoice retry --list` before trying again.

### Authentication fails (401 or 403)

```text
ASR authentication failed (HTTP 401/403): …
```

1. Run `taskvoice doctor`. The failing row says which [credential source](configuration.md#api-keys) was used or whether the request had no key.
2. If the key comes from a variable, check that it is exported in the shell (or hotkey daemon) that runs taskvoice.
3. Correct the key. The lookup order is in [API keys](configuration.md#api-keys).

Doctor may also fail earlier with ``env var `NAME` is not set``. Export that variable, or run `taskvoice init`.

### Not found (404)

```text
LLM endpoint or model not found (HTTP 404) at `URL` (model `MODEL`)
```

1. Check that `asr.base_url` or `llm.base_url` in your config (or environment override) ends with your server's API prefix, usually `/v1`. The `URL` in the message shows the server origin. Check your configured `base_url` for the path.
2. Check that `MODEL` is a model your server serves.

[Connect your servers](connect-servers.md) explains how `base_url` becomes the request path.

### Other server errors

You see ``ASR server returned HTTP STATUS from `URL`: …`` (or `LLM server …`). The corresponding row in `doctor` suggests what to check.

1. If the server rejected the model, set `asr.model` or `llm.model` to one it serves.
2. If the path does not accept the request, check the API prefix in `base_url`.
3. If the server failed while handling the request, check its logs. A model that is not loaded often shows up this way.

### Timeouts

You see `ASR request timed out after …` or `LLM request timed out after …`.

1. Raise `asr.timeout_secs`, `llm.timeout_secs` or, for meeting summaries, `meeting.llm_timeout_secs`. Longer recordings already get more speech-to-text time.
2. Check the server’s load. A model that is still loading can take a while.
3. For the LLM, use a faster model or turn off thinking (see [Connect your servers](connect-servers.md)).

### TLS errors

You see `TLS handshake with HOST:PORT failed: …`.

1. Check the scheme and host in `base_url`. For a local server listening on plain HTTP, use its `http://127.0.0.1` address with the configured port and API path.
2. For HTTPS, check the server’s certificate and hostname before sending any credentials.

## Microphone

### "Nothing heard"

You see a warning that starts with `Nothing heard from "DEVICE"` and says nothing was saved. The recording was silent or too short.

1. Check that the right input device is selected, not muted, and its level is up.
2. On macOS, allow your terminal app under System Settings → Privacy & Security → Microphone.
3. Run `taskvoice doctor` without `--skip-mic` and speak during the microphone check. It fails on a muted input or denied permission, and warns when the signal is very quiet.

### No input device, or device not found

You see `no audio input device (microphone) found`, or ``audio input device `NAME` not found (available: …)``.

1. Connect a microphone.
2. Set `audio.device` to a name from the `available` list. Use the exact name (any capitalization) or a unique part of it. `taskvoice init` lets you pick by number.
3. Or work without the microphone. Try typing a capture in a terminal.

   ```bash
   taskvoice text "email the reviewers by Friday"
   ```

   Or transcribe a recording. Replace `PATH_TO_AUDIO` with an audio file your speech-to-text server accepts.

   ```bash
   taskvoice record --file PATH_TO_AUDIO
   ```

### The microphone disconnects during a recording

The recording stops and keeps what was captured so far. See [When something fails](undo-and-retry.md#when-something-fails).

## Hotkey

### The hotkey does nothing, or its capture fails

1. Run `taskvoice doctor`. The Hotkey worker row shows any error logged by the most recent hotkey worker run, and the log's path.
2. Make sure the variable named by `api_key_env` (and `TASKVOICE_TASK_BIN`, if you use it) is set in the hotkey daemon's own environment. Daemons do not read your shell profile.
3. Bind the snippet from `taskvoice install hotkey`. It calls taskvoice by its full path, because daemons often lack your `PATH`.
4. On macOS, the app that runs the hotkey may also need microphone access under System Settings → Privacy & Security → Microphone.
5. Find failed hotkey captures with `taskvoice retry --list`.

[Hotkey captures](integrations.md#global-hotkey) save without Review. If they land in the wrong project, check [how taskvoice picks a project](projects.md#how-the-project-is-chosen).

## LLM output

### Every capture becomes one task with your raw words

Check the warning above your words, or in Review if you chose to review them as one task: the receipt then shows `saved word for word`. Press <kbd>s</kbd> at that question to keep them for `taskvoice retry` instead. With `--yes`, such a capture is [kept for `taskvoice retry`](capture.md#when-the-llm-cannot-structure-a-capture) and the command fails, unless you pass `--allow-fallback`. The JSON `warnings` list, `caused by:` and the worker log give the full reason. This example came from a model that referred to a task outside the supplied list.

```text
⚠ LLM reply was unusable: kept your words as one task · [e] edit
    ↳ To get usable replies, set llm.response_format = "json_schema" and llm.disable_thinking = true (taskvoice config edit)
```

```text
LLM structuring failed (LLM returned invalid JSON structure: item[2].target is not in workspace.open_tasks). Kept raw transcript as a todo.
```

1. For a connection or authentication problem (`LLM unreachable`, `LLM rejected the API key`), follow the [server checks](#servers) and the `hint:` line. For an unusable reply, [edit or discard the proposed task](capture.md#when-the-llm-cannot-structure-a-capture) and check the model below. Once it works, `taskvoice retry` picks up the captures that were kept.
2. Run `taskvoice doctor`. The `LLM + JSON` row checks whether the model replies with JSON.
3. With a reasoning model, set `llm.disable_thinking = true` or `llm.reasoning_effort = "none"` (see [Connect your servers](connect-servers.md)).
4. Try a different `llm.model`.

### An answer is empty or a response is too large

taskvoice rejects blank answers and replies containing only reasoning. A saved spoken question stays in the queue. Check that the selected model returns visible answer text. An oversized response also fails. Check the server logs and try a shorter input or a lower output limit. Provider error messages omit raw response bodies because they can repeat sensitive input.

## A command stopped during a write

Check the affected tasks in Taskwarrior before repeating a command whose receipt you lost. Run `taskvoice retry --list` and read the warnings as well as the queue. See [If a write might have succeeded](undo-and-retry.md#if-a-write-might-have-succeeded) for the saved files and how to interpret them.

## Slow captures

The receipt after each capture shows how long taskvoice spent processing it (recording and Review time are not counted). A step that took unusually long is flagged with ▲, as in this receipt.

```text
  undo: taskvoice undo · 6.0s · llm 5.9s ▲
```

1. Add `--timings` to a capture, an `ask` or a meeting to see where the time went. The breakdown goes to stderr after the command finishes, and is not printed with `--json`.

   ```bash
   taskvoice text "email the reviewers by Friday" --timings
   ```

   In this example from a `text` capture, most of the time went to the model. A voice capture also lists `mic open`, `encode` and `asr`.

   ```text
   timings: snapshot 33ms · llm 5905ms (385 tok/s) · commit 56ms · markdown sync 0ms · 10 task calls  [total 5.99s]
   ```

   The task count covers the whole run, including workspace reads and Markdown sync. For `ask`, `snapshot` includes the task queries and preparation of the question context. The model request appears under `llm`.

2. Run `taskvoice perf` to see each step across your recent runs. Use `--last N` for the number of runs and `--since DAYS` to limit the time range. It needs `behavior.record_metrics` (on by default).
3. Match the slowest stage to a change. `perf` can also suggest a fix.

| Slow stage | What to check |
| --- | --- |
| `llm` | Try a smaller model or [turn off thinking](connect-servers.md#reasoning-models-and-json) if supported |
| Frequent JSON repairs | Check that the model follows the JSON instruction |
| `commit` | Check Taskwarrior hooks or sync |
| `asr` | Try a faster speech-to-text model or a server closer to you |

## Known limitations

- **Undo goes strictly newest-first, across all projects.** To revert an older change, you also revert every change made after it, in any project. It does not cover file operations such as `meeting delete`, `retry --drop` or `install --apply`. See [Undo changes and recover failed captures](undo-and-retry.md).
- **`meeting` checks for a terminal late.** Without a terminal, it can record or transcribe and save a summary before refusing to commit proposed tasks. Use `--no-tasks` for notes alone, or `--yes` only for intentional automatic writes.
- **A failed spoken `ask`** is retried in the project saved with it. Whether you asked with `--all` is not saved, so the retried question covers only that project.
- **Taskwarrior's active context is ignored.** Scoping comes from the project only ([How taskvoice picks a project](projects.md)).
- **`--file` sends the audio in one request,** except WAV files given to `meeting`, which are split. WAV files are converted to 16 kHz mono first; very long compressed files depend on your speech-to-text server's limits.
- **Notification failures are silent.** Notifications need Kitty, `osascript` (macOS) or `notify-send` (Linux).
- **Only macOS and Linux are supported.** A build for another system, such as Windows, stops with a compile error, because the capture locks, the hotkey's stop signal and terminal hang-up detection exist only for Unix-like systems.
- **Some files stay until you remove them.** Saved captures remain until retry or deletion. Meeting sessions and Markdown have [separate deletion options](meetings.md#delete-a-meeting). Cooldown stamps also persist. See [Delete your data](privacy.md#delete-your-data).

Next: [Connect your servers](connect-servers.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Configuration](configuration.md)
