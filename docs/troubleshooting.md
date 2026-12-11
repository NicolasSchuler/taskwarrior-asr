# Troubleshooting

For anyone whose setup or captures misbehave: find your symptom, compare the message you see, and follow the numbered fix.

## Start with doctor

```bash
taskvoice doctor
```

- Each row passes (✓), warns (⚠) or fails (✗), and a failing row says what to change. When any row fails, doctor ends with `error: N doctor check(s) failed` and exits with status 1.
- It sends real requests: a short silent clip to the speech-to-text server and a small prompt to the LLM. It writes no tasks.
- On a machine without a microphone, run `taskvoice doctor --skip-mic` (or set `TASKVOICE_DOCTOR_SKIP_MIC=true`).
- For scripts, `taskvoice doctor --json` prints the same checks as JSON.

Other commands print `error:` with the problem, then `caused by:` lines, and often a `hint:` line with the next step.

## Setup

### `task` not found

You see:

```text
taskwarrior binary `task` not found: …
```

1. Install Taskwarrior: `brew install task` on macOS, `sudo apt install taskwarrior` on Debian or Ubuntu.
2. If it is installed somewhere taskvoice does not look, set `TASKVOICE_TASK_BIN` to the full path of `task`. Without it, taskvoice looks on your `PATH`, then in `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin`.

### "Cannot proceed without rc file"

Taskwarrior has no `~/.taskrc` yet. Doctor reports it as `store not initialized`.

1. Run `task` once and let it create `~/.taskrc`.

### Connection refused to 127.0.0.1:8080 or 127.0.0.1:8081

You see a hint that starts with:

```text
hint: no config file was found at PATH, so taskvoice used its built-in endpoints (local servers on 127.0.0.1) …
```

`PATH` is where taskvoice looked for the config file. No file exists there, so taskvoice is using its built-in local endpoints; doctor's Configuration row warns about this too.

1. Run `taskvoice init` to set up your servers (see [Connect your servers](connect-servers.md)).
2. Or, if you meant to use local servers on those ports, start them.

### A setting in your config file seems ignored

You see, for example:

```text
⚠ key `asr.timeout_sec` (did you mean `asr.timeout_secs`?) in PATH is not a taskvoice setting and is ignored
```

1. Read the warning: it names the key it ignored, and usually suggests the setting you meant. `taskvoice doctor` shows all warnings in its Configuration row.
2. Fix the name in the config file. [config.example.toml](../config.example.toml) lists every setting.
3. If the name is right, check doctor's Configuration row for `overridden by`: a `TASKVOICE_*` environment variable may be overriding the file. See [Environment variables](configuration.md#environment-variables).

### The config file is rejected

You see one of these:

- `failed to parse config file PATH: …`: the file is not valid TOML.
- ``invalid `KEY` in PATH: expected …``: a value has the wrong form (the raw value is omitted so secrets are not printed).
- `failed to read config file PATH`: the file named by `--config` or `TASKVOICE_CONFIG` does not exist or cannot be read.

1. Fix the syntax or value at the place the message names, or remove the key to use its default.
2. For a missing file, check the path you gave, or create the file with `taskvoice init --config PATH`, where `PATH` is the file you named.

### "refusing to … (pass --yes …)"

You see, for example:

```text
error: refusing to structure the text: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to commit them without review)
```

Review needs a terminal. In a pipe or script, or with `--json`, there is none, so taskvoice stops before it records or calls a server (`meeting` is the exception; see [Known limitations](#known-limitations)).

1. Run the command in a terminal to review the items.
2. Or add `--yes` to commit without review. See [Captures without review](capture.md#captures-without-review).

### A task went to the wrong project

1. Check where you ran the command: the project comes from the Git repository you are in. See [How the project is chosen](projects.md#how-the-project-is-chosen).
2. Move the task with Taskwarrior. Replace `ID` with the task's ID and `PROJECT` with the right project:

   ```bash
   task ID modify project:PROJECT
   ```

3. Next time, pass `-p PROJECT` to choose the project, or press <kbd>g</kbd> in Review to make an item global.

## Servers

In the messages below, `URL` is the server origin (`scheme://host[:port]`, without path or credentials), `MODEL` is your configured model, and other UPPER_CASE words stand for values from your setup.

### Cannot connect

You see:

```text
could not connect to ASR server at `URL` (after N attempts): connection refused by HOST:PORT …
```

The LLM version says `LLM server`. Other variants report a host name that cannot be resolved, or no connection in time.

1. Check the host and port in `asr.base_url` or `llm.base_url`.
2. For a local server, make sure it is running.
3. For a remote server, check your network, VPN and firewall.

A microphone recording that fails at speech-to-text is saved, and `taskvoice retry` sends it again. See [When something fails](undo-and-retry.md#when-something-fails).

### Authentication fails (401 or 403)

You see:

```text
ASR authentication failed (HTTP 401/403): …
```

1. Run `taskvoice doctor`. The failing row says where the key came from: `TASKVOICE_ASR_API_KEY` or `TASKVOICE_LLM_API_KEY`, the variable named by `api_key_env`, or `api_key` in the file, or that no key was sent.
2. If the key comes from a variable, check that it is exported in the shell (or hotkey daemon) that runs taskvoice.
3. Correct the key. The lookup order is in [API keys](configuration.md#api-keys).

Doctor may also fail earlier with ``env var `NAME` is not set``: export that variable, or run `taskvoice init`.

### Not found (404)

You see:

```text
LLM endpoint or model not found (HTTP 404) at `URL` (model `MODEL`)
```

1. Check that `asr.base_url` or `llm.base_url` in your config (or environment override) ends with your server's API prefix, usually `/v1`. The `URL` in the message shows the server origin; check your configured `base_url` for the path.
2. Check that `MODEL` is a model your server serves.

[Connect your servers](connect-servers.md) explains how `base_url` becomes the request path.

### Other server errors

You see ``ASR server returned HTTP STATUS from `URL`: …`` (or `LLM server …`). Doctor's row adds what to check:

1. If the server rejected the model, set `asr.model` or `llm.model` to one it serves.
2. If the path does not accept the request, check the API prefix in `base_url`.
3. If the server failed while handling the request, check its logs; a model that is not loaded often shows up this way.

### Timeouts

You see `ASR request timed out after …` or `LLM request timed out after …`.

1. Raise `asr.timeout_secs`, `llm.timeout_secs` or, for meeting summaries, `meeting.llm_timeout_secs`. Longer recordings already get more speech-to-text time.
2. Check the server's load; a model that is still loading can take a while.
3. For the LLM, use a faster model or turn off thinking (see [Connect your servers](connect-servers.md)).

### TLS errors

You see `TLS handshake with HOST:PORT failed: …`.

1. If the server does not use TLS, use `http://` in its `base_url`.
2. Otherwise, fix the server's certificate.

## Microphone

### "Nothing heard"

You see a warning that starts with `Nothing heard from "DEVICE"` and says nothing was saved. The recording was silent or too short.

1. Check that the right input device is selected, not muted, and its level is up.
2. On macOS, allow your terminal app under System Settings → Privacy & Security → Microphone.
3. Run `taskvoice doctor` without `--skip-mic` and speak during the microphone check. It fails on a muted input or denied permission, and warns when the signal is very quiet.

### No input device, or device not found

You see `no audio input device (microphone) found`, or ``audio input device `NAME` not found (available: …)``.

1. Connect a microphone.
2. Set `audio.device` to a name from the `available` list: the exact name (any capitalization) or a part of it that matches only one device. `taskvoice init` lets you pick by number.
3. Or work without the microphone. Type the capture:

   ```bash
   taskvoice text "email the reviewers by Friday"
   ```

   Or transcribe a recording. Replace `PATH_TO_AUDIO` with an audio file your speech-to-text server accepts:

   ```bash
   taskvoice record --file PATH_TO_AUDIO
   ```

### The microphone disconnects during a recording

The recording stops and keeps what was captured so far. See [When something fails](undo-and-retry.md#when-something-fails).

## Hotkey

### The hotkey does nothing, or its capture fails

1. Run `taskvoice doctor`. The Hotkey worker row shows any error logged by the most recent hotkey worker run, and the log's path.
2. Make sure the variable named by `api_key_env` (and `TASKVOICE_TASK_BIN`, if you use it) is set in the hotkey daemon's own environment. Daemons do not read your shell profile.
3. Bind the snippet from `taskvoice install hotkey`; it calls taskvoice by its full path, because daemons often lack your `PATH`.
4. On macOS, the app that runs the hotkey may also need microphone access under System Settings → Privacy & Security → Microphone.
5. Find failed hotkey captures with `taskvoice retry --list`.

Hotkey captures are committed without review. If they land in the wrong project, see [How the project is chosen](projects.md#how-the-project-is-chosen). Setup: [Global hotkey](integrations.md#global-hotkey).

## LLM output

### Every capture becomes one task with your raw words

The receipt ends in `· fallback`, and you see a warning that ends in `kept raw transcript as a todo.`, such as:

```text
⚠ LLM unavailable (…); kept raw transcript as a todo.
⚠ LLM returned invalid JSON after retry (…); kept raw transcript as a todo.
```

1. If it says `LLM unavailable` or `LLM repair retry failed`, a request itself failed. The text in parentheses says why; fix it under [Servers](#servers).
2. Run `taskvoice doctor`. The `LLM + JSON` row checks whether the model replies with JSON.
3. With a reasoning model, set `llm.disable_thinking = true` or `llm.reasoning_effort = "none"` (see [Connect your servers](connect-servers.md)).
4. Try a different `llm.model`.

### An answer is empty or a response is too large

Taskvoice rejects blank answers and replies containing only reasoning. A saved spoken question stays in the queue. Check that the selected model returns visible answer text. A response larger than 16 MiB also fails. Check the server logs and try a shorter input or a lower output limit. Provider error messages omit raw response bodies because they can repeat sensitive input.

### A command stopped during a write

Check the affected tasks in Taskwarrior before repeating a command whose receipt you lost. Run `taskvoice retry --list` and read the warnings as well as the queue. See [If a write might have succeeded](undo-and-retry.md#if-a-write-might-have-succeeded) for the saved files and how to interpret them.

## Slow captures

The receipt after each capture shows how long taskvoice spent processing it (recording and Review time are not counted). A step that took unusually long is flagged with ▲, as in this real receipt line:

```text
  undo: taskvoice undo · 6.0s · llm 5.9s ▲
```

1. Add `--timings` to a capture, an `ask` or a meeting to see where the time went. The breakdown goes to stderr after the command finishes, and is not printed with `--json`.

   ```bash
   taskvoice text "email the reviewers by Friday" --timings
   ```

   In this example from a `text` capture, most of the time went to the model. A voice capture also lists `mic_open`, `encode` and `asr`.

   ```text
   timings: snapshot 33ms · llm 5905ms (385 tok/s) · commit 56ms · sync_md 0ms · 10 task calls  [total 5.99s]
   ```

   The task count covers the whole run, including workspace reads and Markdown sync. For `ask`, `snapshot` includes the task queries and preparation of the question context. The model request appears under `llm`.

2. Run `taskvoice perf` to see each step across your recent runs. Use `--last N` for the number of runs and `--since DAYS` to limit the time range. It needs `behavior.record_metrics` (on by default).
3. Act on the slowest step:
   - `llm` takes most of the time: turn off thinking, or use a smaller model.
   - Many replies need a JSON repair: use a model that follows instructions better.
   - `commit` is slow: check your Taskwarrior hooks or sync.
   - `asr` is slow: use a faster speech-to-text model or a closer server.

   `perf` prints a hint when it spots one of the first three.

## Known limitations

- **Undo goes strictly newest-first, across all projects.** To revert an older change, you also revert every change made after it, in any project. It does not cover file operations such as `meeting delete`, `retry --drop` or `install --apply`. See [Undo changes and recover failed captures](undo-and-retry.md).
- **`meeting` checks for a terminal late.** Without a terminal and without `--yes`, it records or transcribes, saves the summary, and only then refuses to commit tasks. Pass `--yes` up front in scripts.
- **A failed spoken `ask`** is retried in the project saved with it. Whether you asked with `--all` is not saved, so the retried question covers only that project.
- **Taskwarrior's active context is ignored.** Scoping comes from the project only ([How taskvoice picks a project](projects.md)).
- **`--file` sends the audio in one request,** except WAV files given to `meeting`, which are split. Very long compressed files depend on your speech-to-text server's limits.
- **Notification failures are silent.** Notifications need Kitty, `osascript` (macOS) or `notify-send` (Linux).
- **Other platforms are untested.** On non-Unix systems the capture locks are not used, so a `taskvoice retry` running at the same time as a capture can pick up that capture.
- **Some files are never cleaned up automatically:** saved captures in `failed/` (until `retry` succeeds or `retry --drop`), meeting sessions and meeting Markdown (until `meeting delete`; the Markdown only with `--delete-markdown`), and `status_cooldown/`. See [Delete your data](privacy.md#delete-your-data).

Next: [Connect your servers](connect-servers.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Configuration](configuration.md)
