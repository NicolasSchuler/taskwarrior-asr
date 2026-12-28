# Configuration reference

Use this reference to find your settings, change how taskvoice works and check which values take effect.

[Create a file](#create-or-edit-the-file) · [Settings](#all-settings) · [API keys](#api-keys) · [Instructions](#custom-instructions) · [Environment](#environment-variables)

## The config file

| Situation | File taskvoice reads |
| --- | --- |
| `--config PATH` given, or `TASKVOICE_CONFIG` set | That file. It must already exist unless you’re running `taskvoice init` |
| Otherwise | `$XDG_CONFIG_HOME/taskvoice/config.toml`, else `~/.config/taskvoice/config.toml` (on macOS too) |
| No file at that path | Built-in defaults, which point at local servers. `taskvoice doctor` warns about this, and about a file without `[asr]` or `[llm]` settings, unless `TASKVOICE_ASR_*` or `TASKVOICE_LLM_*` variables set a server up |

If you’ve changed a setting and it seems to have no effect, check for overrides. Later entries win.

1. The built-in default.
2. The config file, which overrides the default.
3. A `TASKVOICE_*` environment variable, which overrides both. See [Environment variables](#environment-variables).

Command-line flags such as `--no-notify` or `--no-project` change a single run. A repository can add its own settings in `.taskvoice.toml`; those that reach your models or write files into the repository apply only once you approve them. See [Per-repository settings](projects.md#per-repository-settings).

## Create or edit the file

The [setup wizard](getting-started.md#run-the-setup-wizard) writes a private file, for voice or for typed text only. Run again, it changes only the settings you answer differently and keeps the file's comments and other settings.

To change a single setting, use `taskvoice config`. It writes only that setting, keeps comments and keys taskvoice does not know, and creates the file (readable only by you) when there is none.

```bash
taskvoice config path                       # the file taskvoice reads
taskvoice config set llm.base_url http://localhost:8080/v1
taskvoice config get                        # what differs from the defaults
taskvoice config get llm.base_url           # one value in effect
taskvoice config unset llm.base_url         # back to the default
taskvoice config edit                       # open it in $VISUAL or $EDITOR, then check it
```

- `config get` without a setting lists what differs from the defaults and where each value comes from: the config file or an environment variable. `config get --all` lists every setting, and so does `--json` for scripts.
- `config get` never shows an API key, a key pasted into `api_key_env` or a model setting, or a user name, password, query or key in the path of a server address.
- `config set` checks the value as the file is checked and refuses one that would not load. `vocabulary` takes comma-separated terms (`"RoPE, FlashAttention-3"`).
- `config set SETTING -` reads the value from standard input, not shown on a terminal, so a key stays out of your shell history: `taskvoice config set llm.api_key -`, then paste it. A setting name with a value typed into it (`llm.api_key=…`) is refused without repeating the value.
- Pointing a server at another scheme, host or port with `config set`, or returning it to the default address with `config unset`, removes the `api_key` and `api_key_env` saved for the old server, so its key is not sent elsewhere. The command names what it removed.
- `config edit` keeps what you write. If you point a server at another address and leave its key in place, it warns that the key will be sent to the new address.
- `config` works while the file does not load, so you can use it to fix the file.
- A config file that is a symbolic link (into a dotfiles folder, say) stays one: `config set`, `config unset` and the setup wizard change the file it points to, or create it when only its folder exists.

To start from the full example, with every setting, its default and a comment, print it into place. This replaces the file, so do it only when you have none yet.

```bash
mkdir -p "$(dirname "$(taskvoice config path)")"
taskvoice config example > "$(taskvoice config path)"
chmod 600 "$(taskvoice config path)"
```

For [typed text only](connect-servers.md#text-only-setup), `[llm]` is all you need. Without it, taskvoice expects a language model at `http://127.0.0.1:8080/v1`.

## All settings

`taskvoice config example` prints every setting with its default and a comment (the same as [config.example.toml](../config.example.toml) in the repository). You can omit any key to use its default. Settings marked "Advanced" there are for special setups: most people never need them. The table covers common changes.

| Setting | Change it to |
| --- | --- |
| `asr.base_url`, `asr.model`, `llm.base_url`, `llm.model` | Use other servers or models. See [Connect your servers](connect-servers.md) |
| `asr.api_key_env`, `llm.api_key_env` | Name the environment variable that holds a server's key. See [API keys](#api-keys) |
| `asr.language` | Tell the speech server which language you speak instead of letting it guess |
| `asr.command` | Transcribe with a program on your computer instead of a server. See [Transcribe with a local command](connect-servers.md#transcribe-with-a-local-command) |
| `asr.extra_fields`, `llm.extra_body`, `asr.send_prompt` | Send server options taskvoice has no setting for, or leave the vocabulary prompt out. See [Server options without a setting](connect-servers.md#server-options-without-a-setting) |
| `vocabulary` | List names and jargon so they are recognized and spelled correctly |
| `llm.instructions` | Give the language model standing instructions. See [Custom instructions](#custom-instructions) |
| `llm.disable_thinking`, `llm.reasoning_effort` | Make a reasoning model answer directly when its replies are slow or unusable |
| `llm.response_format` | Ask the server for JSON in the shape taskvoice expects. See [Reasoning models and JSON](connect-servers.md#reasoning-models-and-json) |
| `asr.timeout_secs`, `llm.timeout_secs`, `meeting.llm_timeout_secs` | Give slow servers more time |
| `meeting.my_name` | Your name as others say it. Tasks the summary gives to someone else then start as skipped in Review, and `--yes` leaves them out |
| `meeting.asr_concurrency` | Send meeting chunks one at a time (`1`) to a speech server that cannot hold two requests, or more at once to a fast one. See [Live transcription and chunks](meetings.md#live-transcription-and-chunks) |
| `meeting.speakers` | Ask the speech server to tell speakers apart in meetings (off by default). See [Speakers](meetings.md#speakers) |
| `meeting.system_audio_device` | Take what the computer plays from another output (macOS) or a monitor input (Linux) when a meeting records it with `--system-audio`. See [Record what the computer plays](meetings.md#record-what-the-computer-plays) |
| `ask.context_chars` | Send more or less task data with an [`ask` question](daily-use.md#ask-questions): more covers more tasks, less answers sooner on a slow local model |
| `llm.embedding_model` | Let `ask` find tasks and findings [by meaning](daily-use.md#search-by-meaning) with an embedding model on your language model server (off by default) |
| `agents.harvest_sessions`, `agents.harvest_max_chars` | Let a coding agent's session-end hook put findings and tasks from the end of each session in the inbox (off by default; never read from a `.taskvoice.toml`). See [Keep what a session found](coding-agents.md#keep-what-a-session-found) |
| `audio.device` | Record from a microphone other than the system default |
| `audio.stop_after_silence_secs` | End a recording by itself after this many seconds of quiet once you have spoken (off by default). See [Stop after silence](capture.md#stop-after-silence) |
| `behavior.finding_tag` | Mark findings with another tag |
| `behavior.inbox_tag` | Tag the tasks and findings that captures save without Review, so you can check them later. See [Captures without review](capture.md#captures-without-review) |
| `behavior.annotate_transcript` | Stop adding the raw transcript to new tasks and findings from captures |
| `behavior.notify` | Turn desktop notifications off |
| `behavior.notify_task_text` | Show task descriptions in notifications, not only task numbers and counts. See [Notifications](privacy.md#notifications) |
| `behavior.hotkey_inbox` | Save nothing from the hotkey without Review: with `true`, whole captures wait in [the inbox](capture.md#review-captures-later-the-inbox). Off (the default), new tasks and findings are saved at once and only changes to existing tasks wait there. For one capture, `toggle --inbox` and `toggle --no-inbox` override it |
| `behavior.on_event` | Run your own command when a recording starts or stops, when a capture is saved or fails, and when one starts to wait in the inbox, for a status bar. Only in your config file. See [Show the recording in a status bar](integrations.md#show-the-recording-in-a-status-bar) |
| `ui.plain` | Always run as with `--plain`: no animations or color, and Review as lines of text with prompts ([Plain mode](keys.md#plain-mode)). `init`, `config` and `trust` run before the file is read, so they still need `--plain` |
| `behavior.remember_spellings` | Stop sending the spellings you [remembered](capture.md#remember-corrected-spellings) with `taskvoice spellings add`, without deleting them |
| `behavior.single_active` | Keep one task active at a time: starting a task in [Today or Triage](keys.md#today) stops the others of the list in the same change (off by default) |
| `meeting.dir` | Save meeting summaries in a folder of your choice |

## Warnings and errors

A key taskvoice does not know is ignored, with a warning that names it. When the name is close to a real setting (even one left unset by default), the warning suggests it. Example output follows.

```text
⚠ key `asr.timeout_sec` (did you mean `asr.timeout_secs`?) in /home/you/.config/taskvoice/config.toml is not a taskvoice setting and is ignored
```

- A server address without `http://` or `https://` (such as `localhost:8080`) is reported when the config loads, with the corrected address when it is safe to print (`http://localhost:8080`). Requests to that server fail until you fix it. Other commands keep working.
- An `api_key_env` that is not a valid variable name (letters, digits and `_`, not starting with a digit) is reported and ignored. If it holds a pasted key, move it to `api_key`.
- A model setting (`asr.model`, `llm.model`, `llm.embedding_model`) that looks like a key is reported, and `config get`, `doctor`, errors, notifications and `perf.jsonl` show `(hidden: looks like a key)` in its place. The request still sends it as the model's name.
- Warnings never show the values from your file or environment, and TOML parse errors (for both `config.toml` and `.taskvoice.toml`) never quote the file or echo invalid option values, so neither can leak a key.
- Commands print warnings on stderr, except with `--json` and `status --oneline` (the hotkey worker writes them to its log). `taskvoice doctor` shows them all in its Configuration row, together with the file in use and the names of the `TASKVOICE_*` variables that override a setting (not `TASKVOICE_CONFIG`, `TASKVOICE_STATE_DIR` or `TASKVOICE_DOCTOR_SKIP_MIC`, which choose files or checks).
- A request timeout or sample rate too small to work is raised to the least that does, with a warning; `config set` refuses one.
- Invalid TOML stops the command, except `taskvoice doctor`, which reports it and checks what does not depend on the file. The error gives the location and a diagnosis. A value of the wrong type names the setting and what it must be, for example ``line 2, col 16: `asr.timeout_secs` must be a whole number``. An invalid `behavior.default_due_time` names the field and the accepted time formats.

## API keys

> **Changing servers by hand?** Editing `base_url` in the file leaves `api_key` and `api_key_env` in place. Remove or replace both for that server. Before testing, check the matching `TASKVOICE_*_API_KEY` and `TASKVOICE_*_API_KEY_ENV` overrides in the shell or hotkey daemon. An old key could otherwise go to the new host.

Each server's key is looked up in this order. The first one that is set and not blank wins.

1. `TASKVOICE_ASR_API_KEY` or `TASKVOICE_LLM_API_KEY`, which hold the key itself.
2. The environment variable named by `asr.api_key_env` or `llm.api_key_env`.
3. The key written in the file as `asr.api_key` or `llm.api_key`.

With none of them, requests are sent without authentication, which is what most local servers expect.

Prefer `api_key_env` to keep the key out of the config file. Both servers can [use the same environment variable](connect-servers.md#where-api-keys-go) if they share credentials.

```toml
[asr]
api_key_env = "OPENAI_API_KEY"

[llm]
api_key_env = "OPENAI_API_KEY"
```

- When `taskvoice init` asks for a key, type a variable name, paste a key, or type `none` to remove a saved key. <kbd>Enter</kbd> takes the answer shown; if none is shown, no key is saved for that server.
- In the wizard, changing the scheme, host or port drops the saved key and variable name for that server, so the old key is not sent to the new one. Changing only the path or spelling out the default port keeps the same server.
- A different server selected through `TASKVOICE_ASR_BASE_URL` or `TASKVOICE_LLM_BASE_URL` also ignores credentials saved for the original server. Explicit runtime key overrides still apply, even after choosing `none` in the wizard. Unset the matching `TASKVOICE_*_API_KEY` and `TASKVOICE_*_API_KEY_ENV` variables to disable those overrides.
- An `api_key_env` value that is not a valid variable name is ignored, with a warning when the config loads. If the server then rejects the request, the error (also shown by `taskvoice doctor`) says the value looks like a pasted key.
- Hotkey daemons do not read your shell's startup files, so the variable must also be set in the daemon's environment. See [Global hotkey](integrations.md#global-hotkey).

## Custom instructions

Instructions tell the language model how to sort a capture into tasks or summarize a meeting. They do not affect `ask` or `digest --summarize`. They come from three places, merged in this order with duplicates removed.

1. `llm.instructions` in the config file, for every capture and meeting.
2. `instructions` in a repository's `.taskvoice.toml`, for that repository, once you approve them. See [Approve text for your models](projects.md#approve-text-for-your-models).
3. `-i TEXT` or `--instructions TEXT`, for one run.

```toml
[llm]
instructions = "Keep task descriptions short and tag GPU experiments with +gpu"
```

```bash
taskvoice text -i "only deadlines" "email the reviewers by Friday and maybe tidy up the figures"
```

- `TASKVOICE_LLM_INSTRUCTIONS` replaces `llm.instructions`. Set it to an empty string to clear the configured instructions.
- `-i` works with bare `taskvoice`, `record`, `text`, `toggle`, `meeting`, `meeting reprocess` and `inbox` (but not `inbox --list` or `inbox --drop`). With `toggle` it applies to the press that starts a recording. Every other command rejects it with an error, because nothing would use it.

## Environment variables

Most settings in the config file have a matching environment variable that overrides the file. The four file-only settings (`asr.command`, `asr.extra_fields`, `llm.extra_body` and `behavior.on_event`) have no environment variable and are read only from `config.toml`. (When `behavior.on_event` runs your command, taskvoice passes `TASKVOICE_EVENT`, `TASKVOICE_PROJECT`, `TASKVOICE_COUNT` and `TASKVOICE_SOURCE` to it; see [Show the recording in a status bar](integrations.md#show-the-recording-in-a-status-bar).) Use these naming rules for the rest.

- **`TASKVOICE_<SECTION>_<KEY>`** in upper case. For example, `asr.base_url` is `TASKVOICE_ASR_BASE_URL` and `meeting.keep_audio` is `TASKVOICE_MEETING_KEEP_AUDIO`.
- **`[behavior]` keys drop the section.** For example, `behavior.notify` is `TASKVOICE_NOTIFY` and `behavior.default_due_time` is `TASKVOICE_DEFAULT_DUE_TIME`.

Some variables have special behavior or control paths.

| Variable | What it does |
| --- | --- |
| `TASKVOICE_VOCABULARY` | Comma-separated terms added to `vocabulary`. It does not replace the list, and terms already there (in any letter case) are skipped |
| `TASKVOICE_ASR_API_KEY`, `TASKVOICE_LLM_API_KEY` | The key itself. It wins over `api_key_env` and `api_key`. See [API keys](#api-keys) |
| `TASKVOICE_LLM_INSTRUCTIONS`, `TASKVOICE_LLM_EMBEDDING_MODEL`, `TASKVOICE_INBOX_TAG`, `TASKVOICE_MEETING_DIR`, `TASKVOICE_MEETING_MY_NAME` | An empty value clears the setting. For every other config-setting variable, plus `TASKVOICE_STATE_DIR` and `TASKVOICE_TASK_BIN`, an empty value counts as not set |
| `TASKVOICE_PLAIN` | The same as `ui.plain`, named like the `--plain` flag it makes permanent |
| `TASKVOICE_CONFIG` | Path of the config file, the same as `--config`. An empty value is an error that names the variable (exit code 2): unset it to use the default file. Whitespace is treated as part of the path |
| `TASKVOICE_STATE_DIR` | The state directory, where taskvoice keeps undo history, saved captures, meetings and logs. Default: `$XDG_STATE_HOME/taskvoice`, else `~/.local/state/taskvoice`. [Privacy and your data](privacy.md) lists what is inside |
| `TASKVOICE_TASK_BIN` | Path of the Taskwarrior binary. Without it, taskvoice runs `task` from your `PATH`, then looks in `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin` |
| `TASKVOICE_CLIPBOARD_COMMAND` | Path of a program that prints the clipboard, for [`--clipboard`](capture.md#attach-the-clipboard). It runs without arguments. Without it, taskvoice runs `pbpaste` on macOS, else `wl-paste`, `xclip` or `xsel`. Empty counts as not set |
| `TASKVOICE_DOCTOR_SKIP_MIC` | The same as `doctor --skip-mic` when it is a yes value (see [Accepted values](#accepted-values)). Empty counts as not set. Any other value also skips the microphone check, with a warning in the Configuration row |

### Accepted values

- For yes-or-no settings, these variables accept `true`/`false`, `yes`/`no`, `on`/`off` or `1`/`0`, in any letter case. The config file itself takes TOML's `true` or `false`.
- A value taskvoice cannot read is ignored with a warning that names the variable and the expected form, never the value. Example output follows.

  ```text
  ⚠ ignoring TASKVOICE_NOTIFY: expected true/false, yes/no, on/off or 1/0
  ```

### Other variables taskvoice reads

| Variable | Used for |
| --- | --- |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME` | Base folders for the config file, the state directory and, for `taskvoice install kitty --apply`, `kitty.conf` |
| `NO_COLOR` | Turns off colors |
| `VISUAL`, then `EDITOR` | The editor that <kbd>E</kbd> opens on the Review screen and `taskvoice config edit` opens (`vi` when neither is set) |
| `TASKRC`, `TASKDATA` | Read by Taskwarrior itself. taskvoice passes them through to `task`, so they select which Taskwarrior database it uses |
| `KITTY_WINDOW_ID`, `TERM`, `TMUX` | Detecting Kitty. Inside tmux, notifications go through the system notifier instead of Kitty |

Next: [Connect your servers](connect-servers.md) · [How taskvoice picks a project](projects.md) · [Privacy and your data](privacy.md)
