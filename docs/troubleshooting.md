# Troubleshooting

Find the symptom or message you see and follow its steps.

| What happened? | Where to start |
| --- | --- |
| A command stopped during a write | [Check for changes before retrying](#a-command-stopped-during-a-write) |
| The task is in the wrong project | [Check the repository and move it](#a-task-went-to-the-wrong-project) |
| Taskwarrior, `~/.taskrc`, or the config file is missing or rejected | [Check setup](#setup) |
| A setting in `config.toml` seems ignored | [Check unknown keys and overrides](#a-setting-in-your-config-file-seems-ignored) |
| “refusing to … (pass `--yes` …)” | [Running without a terminal](#refusing-to--pass---yes-) |
| “written by a newer taskvoice” | [Use one version](#written-by-a-newer-taskvoice) |
| A server is not reachable or timed out | [Check the connection](#cannot-connect) or [a timeout](#timeouts) |
| A server refuses the key, address, model or TLS certificate | [Check credentials](#authentication-fails-401-or-403), [URL and model](#not-found-404) or [TLS](#tls-errors) |
| The microphone is silent, missing or disconnects | [Check the microphone](#microphone) |
| The global hotkey does nothing or missed a change | [Check the hotkey](#hotkey) |
| I got one task containing everything I said, or an empty answer | [Check language model output](#language-model-output) |
| I can’t find what I said | Run `taskvoice inbox`: captures that failed or wait for you are there |
| A meeting failed to save tasks, or a coding agent / `import` misbehaved | [Meeting recovery](meetings.md#when-writing-tasks-fails), [coding-agent checks](coding-agents.md#check-the-connection), or [import rules](integrations.md#import-recordings-from-a-synced-folder) |
| A Git worktree or bare repo picked an unexpected project | [Worktrees and repository rules](projects.md#worktrees) |
| Captures take too long | [Measure each step](#slow-captures) |

## Start with doctor

For direct task commands, first try `taskvoice today --plain`. Missing servers don’t prevent those commands from working.

For captures, `doctor` checks the microphone on your computer and sends a short silent clip and a small prompt to your servers. It makes no task changes.

```bash
taskvoice doctor
```

- `doctor` shows failures (✗) and warnings (⚠), and counts the checks that passed (✓) and those skipped or not set up (○). `taskvoice doctor --all` shows every check. Only failures set the exit code to 1.
- **Next steps** at the end lists what to do about each problem, with the command to run where one does it. UPPERCASE words in a command, such as `ADDRESS`, stand for your own values.
- A server you have not set up is no problem. `doctor` still tries its built-in local address and reports "not set up" when nothing usable answers there. The microphone is checked only when voice capture is set up. So a typed-only or agent-only setup passes.
- With `asr.command` set, the "Speech server" row runs your program on the silent clip. With `llm.embedding_model` set, the "Language model" row also tests that model, and warns when it fails (`ask` then matches words only).
- `--skip-mic`, `--skip-asr` and `--skip-llm` leave out the microphone, the speech server or the language model. `TASKVOICE_DOCTOR_SKIP_MIC=true` also skips the microphone.
- The "Integrations" row names the Kitty overlay keys and the [coding agents](integrations.md#coding-agents) that are set up.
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

Taskwarrior has no `~/.taskrc` yet. `doctor` reports it as `store not initialized`.

1. Run `task` once and let it create `~/.taskrc`.

### Connection refused to 127.0.0.1:8080 or 127.0.0.1:8081

```text
error: The language model is not reachable (127.0.0.1:8080), so nothing was written to Taskwarrior. Your words are kept at …
  hint: No language model is set up yet. Set one up with `taskvoice init`, or save a task without one: `taskvoice add "…"`.
```

taskvoice has no config file, so it tries its built-in local addresses. `doctor` warns about this in its "Configuration" row.

- To look around first, take the tour with `taskvoice try`, or save tasks as you type them with `taskvoice add`. Neither needs a server.
- If you intended to use local servers on those ports, start them.
- Otherwise, [set up your own servers](connect-servers.md). For typed captures, only the language model is required.

### "no speech server is set up"

`taskvoice` and `record` stop with `no speech server is set up, so taskvoice did not start recording`. They check this before the microphone opens, so you don’t speak for nothing. The hotkey shows a `taskvoice · not recording` notification instead.

1. Run `taskvoice init` and choose voice, or start the speech server you meant to use.

A server you did set up is not checked first. If it is down, your recording waits in `taskvoice inbox`.

### A setting in your config file seems ignored

```text
⚠ key `asr.timeout_sec` (did you mean `asr.timeout_secs`?) in PATH is not a taskvoice setting and is ignored
```

1. Read the warning. It names the key it ignored, and usually suggests the setting you meant. `taskvoice doctor` shows all warnings in its "Configuration" row.
2. Fix the name in the config file (`taskvoice config edit`). `taskvoice config example` lists every setting.
3. If the name is right, look for `overridden by` in the "Configuration" row of `taskvoice doctor --all`. A `TASKVOICE_*` environment variable may be overriding the file. See [Environment variables](configuration.md#environment-variables).

### The config file is rejected

Match the beginning of the message to the cause.

- `failed to parse config file PATH: …` means the file contains invalid TOML, or a value of the wrong type. The message names the line, the setting and what it must be, such as ``line 2, col 16: `asr.timeout_secs` must be a whole number``.
- ``invalid `KEY` in PATH: expected …`` means a value has the wrong form (the raw value is omitted so secrets are not printed).
- `failed to read config file PATH` means the file named by `--config` or `TASKVOICE_CONFIG` does not exist or cannot be read.

1. Open the file with `taskvoice config edit` and fix the syntax or value at the place the message names, or remove the key to use its default.
2. For a missing file, check the path you gave, or create the file with `taskvoice init --config PATH`, where `PATH` is the file you named.

### "refusing to … (pass --yes …)"

```text
error: refusing to sort the text into tasks: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to save them without Review)
```

[Review needs a terminal](scripting.md#running-without-a-terminal) on stdin and stderr and is disabled by `--json`. For captures, taskvoice checks before recording or contacting a server. [Meetings check later](#known-limitations).

- To review the changes, run the command in an interactive terminal without `--json`.
- Only use `--yes` if you want to [save the proposals without Review](capture.md#captures-without-review).

### "written by a newer taskvoice"

```text
error: undo history cannot be used by this version of taskvoice
  caused by: the newest batch in /Users/you/.local/state/taskvoice/history.jsonl was written by a newer taskvoice (format 2; this version reads up to format 1), so this version leaves it untouched
```

Two versions of taskvoice share one state directory, for example a Homebrew and a `cargo install` copy, or a hotkey that starts an older path. Undo history, saved captures, meetings and timing records carry a format version. An older taskvoice refuses what a newer one wrote instead of skipping it: it does not undo an older change or open an older capture or meeting in its place. The record stays untouched.

1. List the installed copies, and their versions.

   ```bash
   which -a taskvoice
   taskvoice --version
   ```

2. Run the command with the newer copy, or update the older one. Point the hotkey or desktop shortcut at the same copy.

`taskvoice meeting list` names the meetings it cannot read, and `taskvoice perf` says how many timing records it left out. You can still discard a waiting capture by name with `taskvoice inbox NAME --drop`.

### A task went to the wrong project

1. Check where you ran the command. The project usually comes from the Git repository you are in. See [How the project is chosen](projects.md#how-the-project-is-chosen).
2. Move the task with Taskwarrior. Replace `ID` with the task's ID and `PROJECT` with the right project.

   ```bash
   task ID modify project:PROJECT
   ```

3. Next time, pass `-p PROJECT` to choose the project, or change the project in Review: press <kbd>e</kbd> on the card. `-` in the project field means no project.

## Servers

In the messages below, `URL` is the server origin (`scheme://host[:port]`, without path or credentials), `MODEL` is your configured model, and other UPPER_CASE words stand for values from your setup.

### Cannot connect

```text
could not connect to the speech server at `URL`: connection refused by HOST:PORT
```

For the language model, the message says `the language model server`. It can also report a host name that cannot be resolved, or no connection in time. taskvoice tries again when a connection times out or breaks off, and the message then includes `(after N attempts)`.

1. Check the host and port in `asr.base_url` or `llm.base_url`.
2. For a local server, make sure it is running.
3. For a remote server, check your network, VPN and firewall.
4. Open what you said with `taskvoice inbox` once the server answers. See [recover a failed capture](undo-and-retry.md#retry-a-saved-capture).

### Authentication fails (401 or 403)

```text
the speech server refused the API key (HTTP 401/403): …
```

1. Run `taskvoice doctor`. It says which [key](configuration.md#api-keys) was used or that no key was sent.
2. If the key comes from a variable, check that it is exported in the shell (or hotkey daemon) that runs taskvoice.
3. Correct the key. `taskvoice init` asks for it again, or set it as described in [API keys](configuration.md#api-keys).

If `doctor` says ``env var `NAME` is not set``, export that variable or run `taskvoice init`.

### Not found (404)

```text
the language model server has no such address or model (HTTP 404): `URL` (model `MODEL`)
```

1. Check that `asr.base_url` or `llm.base_url` ends with your server's API prefix, usually `/v1`. The message shows the address without its path, so look in your config (`taskvoice config get`).
2. Check that `MODEL` is a model your server serves.

[Connect your servers](connect-servers.md#what-base_url-means) explains how `base_url` becomes the request path.

### Other server errors

You see ``the speech server at `URL` answered HTTP STATUS: …`` (or `the language model server at …`). `doctor` suggests what to check.

1. If the server rejected the model, set `asr.model` or `llm.model` to one it serves.
2. If the path does not accept the request, check the API prefix in `base_url`.
3. If the server failed while handling the request, check its logs. A model that is not loaded often shows up this way.

### Timeouts

You see ``the speech server at `URL` did not answer within …`` or ``the language model at `URL` did not answer within …``.

1. Raise `asr.timeout_secs`, `llm.timeout_secs` or, for meeting summaries, `meeting.llm_timeout_secs`. Longer recordings get more time by themselves.
2. Check the server’s load. A model that is still loading can take a while.
3. For the language model, use a faster one or [turn off thinking](connect-servers.md#reasoning-models-and-json).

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

   Or transcribe a recording. Replace `PATH_TO_AUDIO` with an audio file your speech server accepts.

   ```bash
   taskvoice record --file PATH_TO_AUDIO
   ```

### The microphone disconnects during a recording

The recording stops and keeps what was captured so far. See [When something fails](undo-and-retry.md#when-something-fails).

## Hotkey

### The hotkey does nothing, or its capture fails

1. Find what you said with `taskvoice inbox --list`. Captures that failed wait there, and `taskvoice inbox` opens the oldest.
2. Run `taskvoice doctor`. The "Hotkey worker" row shows the error the latest hotkey capture logged, and the log's path.
3. Make sure the variable named by `api_key_env` (and `TASKVOICE_TASK_BIN`, if you use it) is set in the hotkey daemon's own environment. Daemons do not read your shell profile.
4. Bind the snippet for your hotkey program. `taskvoice install hotkey` lists the programs, and `taskvoice install hotkey --tool NAME` prints the snippet for one. It calls taskvoice by its full path, because daemons often lack your `PATH`.
5. On macOS, the app that runs the hotkey may also need microphone access under System Settings → Privacy & Security → Microphone.

### A hotkey capture did not change a task

[Hotkey captures](integrations.md#global-hotkey) save new tasks and findings at once. Changes to existing tasks, such as marking one done, wait for you.

1. Run `taskvoice inbox` and confirm them.

If a task landed in the wrong project, check [how taskvoice picks a project](projects.md#how-the-project-is-chosen).

## Language model output

### Every capture becomes one task with your raw words

The language model could not sort your words into tasks, and they were saved as one task, word for word. That happens only when you press <kbd>Enter</kbd> on the screen below, or with `--allow-fallback`.

```text
  ⚠ The language model's reply could not be used. Your words are kept.
    ↳ Try again. If it keeps happening, set `llm.response_format = "json_schema"` and
      `llm.disable_thinking = true` with `taskvoice config edit`.

  [r] try again · [Enter] review as one task · [s] keep in the inbox · [Esc] discard
```

1. Press <kbd>s</kbd> to keep the words until the model works. `taskvoice inbox` opens them again.
2. Read the ⚠ line. If the server is not reachable or refuses the key, follow the [server checks](#servers).
3. If the reply could not be used, run `taskvoice doctor`. Its "Language model" row checks whether the model replies in the form taskvoice needs.
4. With a reasoning model, set `llm.disable_thinking = true` or `llm.reasoning_effort = "none"`. See [Reasoning models and JSON](connect-servers.md#reasoning-models-and-json).
5. Try a different `llm.model`.

With `--yes`, the command fails instead and keeps the words for `taskvoice inbox`. See [captures without Review](capture.md#captures-without-review).

"No task or finding in these words" is not a failure: the model found nothing to save.

### An answer is empty or a response is too large

taskvoice rejects blank answers and replies that contain only the model’s reasoning. A spoken question then waits in `taskvoice inbox`. Check that the model returns visible text. For a reply that is too large, check the server logs, and try a shorter input or a lower output limit. Error messages leave out the server’s reply because it can repeat what you said.

## A command stopped during a write

Check the affected tasks in Taskwarrior before repeating a command whose receipt you lost. Run `taskvoice inbox --list` and read the warnings as well as the list. See [If a write might have succeeded](undo-and-retry.md#if-a-write-might-have-succeeded) for the saved files and how to interpret them.

## Slow captures

1. Add `--timings` to a capture, an `ask` or a meeting to see where the time went. It is not printed with `--json`.

   ```bash
   taskvoice text "email the reviewers by Friday" --timings
   ```

   In this example output, most of the time went to the language model (`llm`). A voice capture also lists `mic open`, `encode` and `asr`, the speech server.

   ```text
   timings: snapshot 1ms · llm 14007ms (4 tok/s) · commit 85ms · markdown sync 0ms · 10 task calls  [total 14.09s]
   ```

2. Run `taskvoice perf` to see each step across your recent runs. `--last N` and `--since DAYS` choose which ones. It needs `behavior.record_metrics` (on by default).
3. Match the slowest step to a change. `perf` can also suggest a fix.

| Slow step | What to check |
| --- | --- |
| The language model (`llm`) | Try a smaller model or [turn off thinking](connect-servers.md#reasoning-models-and-json) if supported |
| The language model, with many `replies repaired` in `perf` | Try a stronger model |
| Saving to Taskwarrior (`commit`) | Check Taskwarrior hooks or sync |
| The speech server (`asr`) | Try a faster speech model or a server closer to you |

## Known limitations

- **Undo goes strictly newest-first, across all projects.** To revert an older change, you also revert every change made after it, in any project. It does not cover file operations such as `meeting delete`, `inbox --drop` or `install --apply`. See [Undo changes and recover failed captures](undo-and-retry.md).
- **`meeting` checks for a terminal late.** Without a terminal, it can record or transcribe and save a summary before it refuses to save the proposed tasks. Use `--no-tasks` for notes alone, or `--yes` to save the tasks without Review.
- **A failed spoken `ask`** is asked again in the project saved with it. Whether you asked with `--all` is not saved, so `taskvoice inbox` asks about that project only.
- **Taskwarrior's active context is ignored.** Scoping comes from the project only ([How taskvoice picks a project](projects.md)).
- **`--file` sends the audio in one request,** except WAV files given to `meeting`, which are split. WAV files are converted to 16 kHz mono first; very long compressed files depend on your speech server's limits.
- **Notification failures are silent.** Notifications need Kitty, `osascript` (macOS) or `notify-send` (Linux).
- **Only macOS and Linux are supported.** A build for another system, such as Windows, stops with a compile error, because the capture locks, the hotkey's stop signal and terminal hang-up detection exist only for Unix-like systems. Inside WSL2 on Windows, taskvoice builds and runs as Linux for typed captures, direct commands, `--file` audio and MCP; live microphone capture and desktop hotkeys depend on WSL audio and windowing setup and are untested.
- **Some files stay until you remove them.** Waiting captures stay until you save or discard them. Meeting sessions and Markdown have [separate deletion options](meetings.md#delete-a-meeting). Cooldown stamps also persist. See [Delete your data](privacy.md#delete-your-data).

Next: [Connect your servers](connect-servers.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Configuration](configuration.md)
