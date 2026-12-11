# Configuration reference

For anyone who wants to change how taskvoice behaves: find the config file, see how values are layered, and set API keys, custom instructions and environment variables.

## The config file

| Situation | File taskvoice reads |
| --- | --- |
| `--config PATH` given, or `TASKVOICE_CONFIG` set | That file. It must exist; only `taskvoice init` creates a missing one |
| Otherwise | `$XDG_CONFIG_HOME/taskvoice/config.toml`, else `~/.config/taskvoice/config.toml` (on macOS too) |
| No file at that path | Built-in defaults, which point at local servers. `taskvoice doctor` warns about this |

Where a value comes from:

1. The built-in default.
2. The config file, which overrides the default.
3. A `TASKVOICE_*` environment variable, which overrides both. See [Environment variables](#environment-variables).

Command-line flags such as `--no-notify` or `--no-project` change a single run. A repository can add its own settings in `.taskvoice.toml`; see [Per-repository settings](projects.md#per-repository-settings).

## Create or edit the file

There are two ways to create it:

- **Run `taskvoice init`.** The setup wizard asks for your servers, microphone and finding tag, and writes the file readable only by you ([Getting started](getting-started.md) walks through it). Running it again on an existing file asks first, because the rewrite drops the file's comments and any keys taskvoice does not know.
- **Copy the annotated example** from the root of your clone and edit it:

  ```bash
  mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/taskvoice"
  cp config.example.toml "${XDG_CONFIG_HOME:-$HOME/.config}/taskvoice/config.toml"
  ```

  If you put an API key in the copied file, make it private with `chmod 600` on the file.

## All settings

[config.example.toml](../config.example.toml) is the complete list: every setting at its default, each with a comment. A test checks that it matches the built-in defaults and names every setting. Every key is optional; a missing key keeps its default.

Settings people commonly change:

| Setting | Change it to |
| --- | --- |
| `asr.base_url`, `asr.model`, `llm.base_url`, `llm.model` | Use other servers or models. See [Connect your servers](connect-servers.md) |
| `asr.api_key_env`, `llm.api_key_env` | Name the environment variable that holds a server's key. See [API keys](#api-keys) |
| `asr.language` | Tell the speech-to-text server which language you speak instead of letting it guess |
| `vocabulary` | List names and jargon so they are recognized and spelled correctly |
| `llm.instructions` | Give the LLM standing instructions. See [Custom instructions](#custom-instructions) |
| `llm.disable_thinking`, `llm.reasoning_effort` | Make a reasoning model answer directly when its replies are slow or unusable |
| `asr.timeout_secs`, `llm.timeout_secs`, `meeting.llm_timeout_secs` | Give slow servers more time |
| `audio.device` | Record from a microphone other than the system default |
| `behavior.finding_tag` | Mark findings with another tag |
| `behavior.inbox_tag` | Tag what unreviewed captures save, so you can check it later. See [Captures without review](capture.md#captures-without-review) |
| `behavior.annotate_transcript` | Stop adding the raw transcript to new tasks and findings from captures |
| `behavior.notify` | Turn desktop notifications off |
| `meeting.dir` | Save meeting summaries in a folder of your choice |

## Warnings and errors

A key taskvoice does not know is ignored, with a warning that names it. When the name is close to a real setting (even one left unset by default), the warning suggests it, for example:

```text
⚠ key `asr.timeout_sec` (did you mean `asr.timeout_secs`?) in /home/you/.config/taskvoice/config.toml is not a taskvoice setting and is ignored
```

- Warnings never show the values from your file or environment, and TOML parse errors (for both `config.toml` and `.taskvoice.toml`) never quote the file or echo invalid option values, so neither can leak a key.
- Commands print warnings on stderr, except with `--json` and `status --oneline` (the hotkey worker writes them to its log). `taskvoice doctor` shows them all in its Configuration row, together with the file in use and the names of the `TASKVOICE_*` variables that are set.
- Invalid TOML stops the command. The error gives the location and a diagnosis such as a duplicate key or a wrong value type. An invalid `behavior.default_due_time` names the field and the accepted time formats.

## API keys

Each server's key is looked up in this order. The first one that is set and not blank wins:

1. `TASKVOICE_ASR_API_KEY` or `TASKVOICE_LLM_API_KEY`, which hold the key itself.
2. The environment variable named by `asr.api_key_env` or `llm.api_key_env`.
3. The key written in the file as `asr.api_key` or `llm.api_key`.

With none of them, requests are sent without authentication, which is what most local servers expect.

Prefer `api_key_env`: the file then holds only a variable name, and the key stays in your environment. Both servers can name the same variable:

```toml
[asr]
api_key_env = "OPENAI_API_KEY"

[llm]
api_key_env = "OPENAI_API_KEY"
```

- In `taskvoice init`, type a variable name, paste a key, or type `none` to remove a saved key. Pressing <kbd>Enter</kbd> accepts the displayed default. If no default is shown, the file will have no key for that server.
- Changing the scheme, host, or port clears the saved key and variable name for that server. Enter a credential again to use it there. Changing only the path or spelling out the default port keeps the same server. For an LLM without a key at the same base URL as speech-to-text, the wizard can offer the speech-to-text key as the default. It skips that offer when moving an existing LLM setup to another server.
- A different server selected through `TASKVOICE_ASR_BASE_URL` or `TASKVOICE_LLM_BASE_URL` also ignores credentials saved for the original server. Explicit runtime key overrides still apply, even after choosing `none` in the wizard. Unset the matching `TASKVOICE_*_API_KEY` and `TASKVOICE_*_API_KEY_ENV` variables to disable those overrides.
- An `api_key_env` value that is not a valid variable name is ignored. If the server then rejects the request, the error (also shown by `taskvoice doctor`) says the value looks like a pasted key.
- Hotkey daemons do not read your shell's startup files, so the variable must also be set in the daemon's environment. See [Global hotkey](integrations.md#global-hotkey).

## Custom instructions

Instructions steer the LLM pass that structures a capture or summarizes a meeting. They do not affect `ask` or `digest --summarize`. They come from three places, merged in this order with duplicates removed:

1. `llm.instructions` in the config file, for every capture and meeting.
2. `instructions` in a repository's `.taskvoice.toml`, for that repository. See [Per-repository settings](projects.md#per-repository-settings).
3. `-i TEXT` or `--instructions TEXT`, for one run.

```toml
[llm]
instructions = "Keep task descriptions short and tag GPU experiments with +gpu"
```

```bash
taskvoice text -i "only deadlines" "email the reviewers by Friday and maybe tidy up the figures"
```

- `TASKVOICE_LLM_INSTRUCTIONS` replaces `llm.instructions`. Set it to an empty string to clear the configured instructions.
- `-i` works with bare `taskvoice`, `record`, `text`, `toggle`, `meeting`, `meeting reprocess` and `retry` (but not `retry --list` or `retry --drop`). With `toggle` it applies to the press that starts a recording. Every other command rejects it with an error, because nothing would use it.

## Environment variables

Every setting in the config file has a matching environment variable, and most of them simply override the file. The name follows one rule:

- **`TASKVOICE_<SECTION>_<KEY>`** in upper case. For example, `asr.base_url` is `TASKVOICE_ASR_BASE_URL` and `meeting.keep_audio` is `TASKVOICE_MEETING_KEEP_AUDIO`.
- **`[behavior]` keys drop the section.** For example, `behavior.notify` is `TASKVOICE_NOTIFY` and `behavior.default_due_time` is `TASKVOICE_DEFAULT_DUE_TIME`.

Variables that do not simply override a setting, and variables that are not settings:

| Variable | What it does |
| --- | --- |
| `TASKVOICE_VOCABULARY` | Comma-separated terms added to `vocabulary`. It does not replace the list, and terms already there (in any letter case) are skipped |
| `TASKVOICE_ASR_API_KEY`, `TASKVOICE_LLM_API_KEY` | The key itself. It wins over `api_key_env` and `api_key`; see [API keys](#api-keys) |
| `TASKVOICE_LLM_INSTRUCTIONS`, `TASKVOICE_INBOX_TAG`, `TASKVOICE_MEETING_DIR` | An empty value clears the setting. For every other config-setting variable, plus `TASKVOICE_STATE_DIR` and `TASKVOICE_TASK_BIN`, an empty value counts as not set |
| `TASKVOICE_CONFIG` | Path of the config file, the same as `--config`. An empty value is rejected (exit code 2), and whitespace is treated as part of the path |
| `TASKVOICE_STATE_DIR` | The state directory, where taskvoice keeps undo history, saved captures, meetings and logs. Default: `$XDG_STATE_HOME/taskvoice`, else `~/.local/state/taskvoice`. [Privacy and your data](privacy.md) lists what is inside |
| `TASKVOICE_TASK_BIN` | Path of the Taskwarrior binary. Without it, taskvoice runs `task` from your `PATH`, then looks in `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin` |
| `TASKVOICE_DOCTOR_SKIP_MIC` | The same as `doctor --skip-mic`. It accepts only `true` or `false` (empty or other values exit with code 2) |

Values:

- For yes-or-no settings, these variables accept `true`/`false`, `yes`/`no`, `on`/`off` or `1`/`0`, in any letter case. The config file itself takes TOML's `true` or `false`.
- A value taskvoice cannot read is ignored with a warning that names the variable and the expected form, never the value:

  ```text
  ⚠ ignoring TASKVOICE_NOTIFY: expected true/false, yes/no, on/off or 1/0
  ```

Other variables taskvoice reads:

| Variable | Used for |
| --- | --- |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME` | Base folders for the config file, the state directory and, for `taskvoice install kitty --apply`, `kitty.conf` |
| `NO_COLOR` | Turns off colors |
| `VISUAL`, then `EDITOR` | The editor that <kbd>e</kbd> opens on the Review screen (`vi` when neither is set) |
| `TASKRC`, `TASKDATA` | Read by Taskwarrior itself. taskvoice passes them through to `task`, so they select which Taskwarrior database it uses |
| `KITTY_WINDOW_ID`, `TERM`, `TMUX` | Detecting Kitty. Inside tmux, notifications go through the system notifier instead of Kitty |

Next: [Connect your servers](connect-servers.md) · [How taskvoice picks a project](projects.md) · [Privacy and your data](privacy.md)
