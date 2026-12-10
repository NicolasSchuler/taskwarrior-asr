# taskvoice

A single-binary CLI and stdio MCP server for [Taskwarrior](https://taskwarrior.org/), written in Rust. It turns speech or typed text into Taskwarrior tasks and notes through an OpenAI-compatible speech-to-text (ASR) endpoint and an OpenAI-compatible chat-completions LLM, scoped to the Git repository you are working in.

## Contents

- [What it does](#what-it-does)
- [Requirements](#requirements)
- [Quickstart](#quickstart)
- [Everyday use](#everyday-use)
- [Keys](#keys)
- [Output, scripting and exit codes](#output-scripting-and-exit-codes)
- [Projects and context](#projects-and-context)
- [Configuration](#configuration)
- [Data and privacy](#data-and-privacy)
- [Reliability](#reliability)
- [MCP server](#mcp-server)
- [Troubleshooting](#troubleshooting)
- [Limits and known gaps](#limits-and-known-gaps)
- [Development](#development)
- [License](#license)

## What it does

A capture runs through four stages:

1. **Record.** `taskvoice` opens the microphone at once and shows a live waveform. `Enter` stops the recording. You can also pass an existing file with `--file`, or type the text with `taskvoice text`.
2. **Transcribe.** The audio goes to `<asr.base_url>/audio/transcriptions`, together with your vocabulary as a prompt.
3. **Structure.** The transcript goes to `<llm.base_url>/chat/completions` along with a snapshot of your open tasks. The LLM proposes items:
   - **todos**: new tasks
   - **findings**: notes, tagged `+finding` by default
   - **actions** on existing tasks: complete, update, annotate, start, stop, delete, or snooze (set `wait`)
4. **Review and commit.** You check the proposed items on the Review screen and commit them to Taskwarrior with the `task` CLI. Every commit is recorded so `taskvoice undo` can revert it.

Several commands work without the LLM or the microphone: `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `context`, `undo`. Two more modes use the same endpoints: `meeting` records a long session and writes a Markdown summary, and `ask` answers questions about your tasks. The MCP server (`taskvoice mcp`) gives coding agents the same tasks and findings.

## Requirements

| Requirement | Notes |
| --- | --- |
| Rust 1.89 or newer | Edition 2024. CI also checks the build on 1.89. |
| Taskwarrior (`task`) | CI tests against the Ubuntu `taskwarrior` package and Homebrew `task`. Run `task` once first so `~/.taskrc` exists. |
| ASR server | Any OpenAI-compatible `POST /audio/transcriptions` endpoint: a local Whisper-style server or a cloud API. |
| LLM server | Any OpenAI-compatible `POST /chat/completions` endpoint, for example local `llama.cpp` or a cloud API. The model must be able to reply with plain JSON. |
| Microphone | Only for voice capture, `meeting` and spoken `ask`. `text`, `--file` and the zero-LLM commands work without one. |
| Linux build | Needs the ALSA headers: `sudo apt-get install libasound2-dev`. |
| Desktop notifications (optional) | Kitty OSC 99 inside Kitty (not under tmux). Otherwise `osascript` on macOS or `notify-send` on Linux. |

The CI workflow builds and tests on Ubuntu and macOS. Other platforms are untested.

## Quickstart

1. Install Taskwarrior and initialise it:
   ```bash
   brew install task            # macOS
   sudo apt install taskwarrior # Debian/Ubuntu
   task                         # creates ~/.taskrc on first run
   ```
2. Build and install taskvoice from this repository:
   ```bash
   cargo install --path .
   ```
3. Start (or choose) an ASR server and an LLM server. Both base URLs must end in `/v1`. The built-in defaults are `http://127.0.0.1:8081/v1` for ASR and `http://127.0.0.1:8080/v1` for the LLM.
4. Write the configuration. Choose one of these:
   - Run the wizard. It asks for the ASR and LLM URL, model and API key, the microphone and the finding tag, then saves `~/.config/taskvoice/config.toml` with mode 0600:
     ```bash
     taskvoice init
     ```
   - Copy the annotated example and edit it:
     ```bash
     mkdir -p ~/.config/taskvoice
     cp config.example.toml ~/.config/taskvoice/config.toml
     ```
   Running `init` later rewrites the file and drops its comments and any unknown keys.
5. If an endpoint needs a key, export it and reference it with `api_key_env` (see [API keys](#api-keys)):
   ```bash
   export OPENAI_API_KEY=...
   ```
6. Check everything:
   ```bash
   taskvoice doctor
   ```
   `doctor` checks the configuration, Taskwarrior, the microphone (a 1.6 s probe), the ASR endpoint, the LLM's JSON output, saved captures, the hotkey worker, and integrations.
   - The ASR check sends one second of silence to your real endpoint.
   - The LLM check sends a short prompt.
   - Use `--skip-mic` on machines without a microphone.
7. Make a first capture inside a Git repository:
   ```bash
   cd ~/src/my-project
   taskvoice          # speak, press Enter, review, press Enter to commit
   ```
   Without a microphone:
   ```bash
   taskvoice text "email the reviewers by Friday"
   ```
8. Optionally add integrations: `taskvoice install kitty`, `taskvoice install shell`, `taskvoice install hotkey` (see [Integrations](#integrations)).

## Everyday use

Global flags go before or after the command: `-y/--yes`, `--plain`, `--json`, `--overlay`, `-p/--project`, `--no-project`, `--no-notify`, `--timings`, `--config`, `-i/--instructions`. `taskvoice <command> --help` lists every option and includes examples.

### Capture by voice or text

```bash
taskvoice                                   # record from the microphone (same as `taskvoice record`)
taskvoice record --file memo.m4a            # transcribe an existing file (any format your ASR server accepts)
taskvoice record -i "only deadlines"        # extra instructions for this capture
taskvoice text "rerun the ablation; lr=1e-2 diverged on fp16"
echo "fix the flaky test" | taskvoice text --yes
```

The Review screen shows each proposed item as a card. It also shows hints when an item looks like an existing open task or a recent finding. If the LLM fails, or returns invalid JSON twice, the raw transcript is proposed as a single todo with a warning.

### Instant zero-LLM commands

```bash
taskvoice add "Run ablation" --due +3d --priority H -t gpu
taskvoice add "Renew passport" --global --due 2027-01-15
taskvoice add "Review PR" --wait tomorrow
taskvoice note "LoRA r=16 matched full fine-tuning" -t lora
taskvoice done 42                 # by ID, #ID or UUID
taskvoice done flaky test         # fuzzy match within the current project
taskvoice done flaky --first      # take the top match when several match
```

`--due` and `--wait` accept `today`, `tomorrow`, `+Nd`, `+Nw`, `YYYY-MM-DD` and `YYYY-MM-DDTHH:MM[:SS]`. A bare date gets `behavior.default_due_time` for `--due` and 09:00 for `--wait`.

`note` annotates the finding with `git: <branch>@<sha>` when `behavior.attach_git_context` is on.

`done` with a query that matches several tasks:
- on a terminal, without `--json` or `--yes`, it shows up to 8 numbered matches to choose from
- otherwise it fails and lists the matches, unless you pass `--first`

### Review your tasks

```bash
taskvoice today                    # alias: focus. Active, overdue and top ready tasks
taskvoice triage --stale-days 30   # one card per task untouched for 30+ days
taskvoice findings rope --tag lora -v   # alias: notes. Search findings; -v shows annotations
taskvoice status                   # counts: active, overdue, ready, stale (14+ days), waiting, saved captures
taskvoice status --oneline --cooldown 60m
taskvoice digest --since 7 --summarize  # Markdown digest; --summarize adds an LLM summary
taskvoice context --format json    # ANSI-free brief for agents or scripts
taskvoice perf --last 50           # latency report from perf.jsonl
```

`today`, `triage`, `findings`, `digest` and `context` take `--all` to cover every project. Each action in `today` and `triage` is its own undo step.

`digest --summarize` still prints the digest when the LLM is unavailable; it prints a warning instead of the summary.

### Ask questions

```bash
taskvoice ask "what did I decide about the tokenizer?"
taskvoice ask                      # speak the question
taskvoice ask --all --file question.wav
```

`ask` sends the LLM these items, with their annotations:
- up to 120 pending tasks
- up to 40 tasks completed in the last 30 days
- up to 100 findings

### Meetings

```bash
taskvoice meeting --title "Weekly sync" -a "Ana,Ben"   # alias: meet. Record live; Enter stops
taskvoice meeting --file call.wav                      # long WAVs are split into chunks
taskvoice meeting --transcript notes.txt --no-tasks    # summary only (`-` reads stdin)
taskvoice meeting list --all
taskvoice meeting show latest --transcript
taskvoice meeting reprocess latest -i "focus on action items"
taskvoice meeting delete 3f2a --delete-markdown
```

Recording and transcription:
- Live recordings are split into chunks of `meeting.chunk_secs`.
- With `live_transcribe` on, chunks are transcribed in the background while you talk.
- `--file` splits a WAV into chunks; other formats are sent as one request.

The summary:
- It is written as Markdown with sections for summary, decisions, topics, action items and findings, open questions, bookmarks, and the transcript.
- Transcripts longer than 32,000 characters are summarised in two passes.
- The file goes to `-o`, else the repository's `meetings_dir`, else `meeting.dir`, else `<state dir>/meetings`.

Tasks:
- Extracted tasks go through the normal Review screen.
- Each task is annotated `meeting: <title> (<file>)`.
- `reprocess` re-runs failed chunks and the summary. It skips task commits for a meeting that already committed tasks, unless you pass `--recommit`.
- Options for `list`, `show`, `reprocess` and `delete` go after the subcommand.

### Undo and retry

```bash
taskvoice undo --dry-run           # show what would be reverted
taskvoice undo                     # revert the newest batch; repeat for older ones
taskvoice retry --list             # captures saved after a failure, with stage and project
taskvoice retry                    # retry the newest one
taskvoice retry <NAME> --yes       # retry one (file name or prefix) without review
taskvoice retry <NAME> --drop      # discard it
```

`undo` reverts the most recent batch from any project. It reverses each kind of change:

| Committed change | How undo reverses it |
| --- | --- |
| New todo | Deleted |
| New finding | Deleted |
| Completed task | Back to pending, and restarted if it was active |
| Deleted task | Back to pending |
| Start or stop | Reversed |
| Annotation | Removed |
| Snooze | Previous `wait` restored |
| Update | Previous fields and tags restored |

`retry` reuses the project, working directory and instructions saved with the capture; `-p` and `-i` override them. See [Reliability](#reliability) for when captures are saved.

### Global hotkey (`toggle`)

`taskvoice toggle` starts a background recording. The next `toggle` stops it, and the capture is then transcribed, structured and committed **without review**. A desktop notification lists what was saved, and `taskvoice undo` reverts it.

`toggle` runs outside a terminal, so its project comes from the last repository you used (see [Projects and context](#projects-and-context)). Bind it to a key with the snippet from `taskvoice install hotkey`.

### Integrations

All `install` targets print a snippet. Only `kitty` and `agy` accept `--apply`.

| Command | Prints | `--apply` |
| --- | --- | --- |
| `taskvoice install kitty` | Overlay mappings: `ctrl+shift+v` capture, `ctrl+shift+alt+v` capture with `--no-project`, `ctrl+shift+a` ask | Appends them to `$XDG_CONFIG_HOME/kitty/kitty.conf` (default `~/.config/kitty/kitty.conf`) |
| `taskvoice install shell` | Aliases `tv`, `tvt`, `tvd`, `tvn`, `tva`, `tvf`, `tvu`, and a `cd` hook that keeps `last_repo` current. You register the hook yourself with zsh `add-zsh-hook chpwd` or bash `PROMPT_COMMAND`, as the snippet explains | Not supported |
| `taskvoice install hotkey` | Bindings for the current platform only: skhd and Hammerspoon on macOS, Hyprland and Sway/i3 on Linux, all of them elsewhere | Not supported |
| `taskvoice install agy` | `agy mcp add taskvoice taskvoice mcp`, a tool allowlist, and an AGENTS.md snippet | Runs the `agy mcp add` command |

The hotkey snippet calls the absolute path of the `taskvoice` binary that printed it, for example:

```text
cmd + shift - v : /Users/you/.cargo/bin/taskvoice toggle
```

It ends with these notes:
- Hotkey daemons do not read your shell rc files, so a key named by `api_key_env`, and `TASKVOICE_TASK_BIN` if you use it, must be set in the daemon's own environment.
- Failed hotkey captures are kept for `taskvoice retry`.

## Keys

The bottom row of each screen lists its keys. When the terminal is too narrow, less important keys are hidden and the row ends in `…`.

**Recording** (`record`, `ask`):

| Key | Action |
| --- | --- |
| `Enter` | Stop and send |
| `Space` | Pause or resume |
| `Esc` / `q` | Cancel (see below) |
| `Ctrl+C` | Cancel at once |

**Transcribing and structuring:** `Esc` cancels; `Ctrl+C` cancels at once. Cancelling discards a microphone recording, so for one longer than 5 seconds the first `Esc` shows a "press again to discard" notice while processing continues: press `Esc` again after a moment to discard (holding the key or tapping twice quickly does not count), or any other key to keep going. Shorter recordings, spoken `ask` questions, `--file` input (the file stays on disk) and typed text are cancelled by the first `Esc`.

**Review:**

| Key | Action |
| --- | --- |
| `Enter` | Commit the items that are not skipped |
| `↑`/`↓` or `k`/`j` | Select an item (with more than one item) |
| `x` or `Space` | Skip or unskip the selected item (with more than one item) |
| `t` | Switch between todo and finding |
| `g` | Switch between global (no project) and the current project |
| `p` | Cycle priority: H, M, L, none |
| `d` | Show or hide the raw `task` commands |
| `e` | Edit all items in `$VISUAL` / `$EDITOR` (default `vi`). The draft is TOML (JSON is also accepted) and includes the transcript |
| `r` | Re-record (voice captures only) |
| `Esc` / `q` | Discard (see below) |
| `Ctrl+C` | Discard at once |

**Confirming a discard.** A recording shorter than 5 seconds is discarded on the first `Esc` or `q`. In a longer recording, and always in Review, the first press shows a "press again to discard" notice. Press again after a moment to discard (holding the key or tapping twice quickly does not count); any other key dismisses the notice, and in a recording `Enter` still sends.

**Meeting recording:**

| Key | Action |
| --- | --- |
| `Enter` | Finish, transcribe and summarise |
| `Space` | Pause or resume |
| `m` | Bookmark this moment |
| `b`, `B` or `M` | Bookmark with a label: type up to 120 characters, `Enter` saves, `Esc` cancels |
| `Esc` / `Ctrl+C` | Discard the recording. Under 10 seconds this happens at once. After that, the first press shows a notice: press `Esc` or `Ctrl+C` again after a moment to discard, `Enter` to finish and save, or any other key to continue |

If you cancel while a meeting is being transcribed, the session is kept and you can resume it with `taskvoice meeting reprocess <id>`.

**Today:**

| Key | Action |
| --- | --- |
| `↑`/`↓` or `k`/`j` | Select |
| `s` | Start or stop |
| `d` | Done |
| `w` | Wait 7 days |
| `a` | Annotate (prompts for a line) |
| `x`, then `y` | Delete |
| `Esc`, `q` or `Ctrl+C` | Quit |

**Triage:**

| Key | Action |
| --- | --- |
| `d` | Done |
| `w` | Wait 7 days |
| `W` | Wait 30 days |
| `p` | Set priority H |
| `k`, `K` or `Enter` | Keep |
| `x`, then `y` | Delete |
| `Esc`, `q` or `Ctrl+C` | Quit |

## Output, scripting and exit codes

**Display modes:**
- `--plain` turns off animations and colour and gives line-oriented output. On a terminal, Review becomes a `Commit? [Y/n]` prompt.
- `NO_COLOR` turns off colour.
- `--json` prints machine-readable JSON on stdout where a command supports it. Captures print the committed batch: `batch_id`, `project`, and `items` with `kind`, `id`, `uuid`, `description` and so on, plus `warnings` when there are any.
- `status --json`, `context --json` (same as `--format json`), `undo --dry-run --json` and `retry --list --json` are useful in scripts. Interactive views (`today`, `triage`) print a plain list when stdout is not a terminal.

**Confirmation:**
- Captures need a terminal for Review. Without one (pipes, cron, scripts), or with `--json`, `record`, `text` and `retry` refuse to run unless you pass `--yes`, which commits without review.
- `meeting` does not check this up front. It saves the summary and then refuses to commit tasks.
- `meeting delete` asks for confirmation and also needs `--yes` when it cannot prompt.

**Messages:**
- Errors, warnings and progress go to stderr; results go to stdout.
- Errors print as `error:`, followed by `caused by:` lines and usually a `hint:`.
- Under `--overlay`, an error also sends a notification and keeps the Kitty overlay open until you press a key.

**Exit codes:**

| Code | When |
| --- | --- |
| 0 | Success. Also when you cancel, or when a recording is dropped as silent ("Nothing heard") |
| 1 | Any error. Also any failing `doctor` check, and a command stopped by SIGTERM or SIGHUP |
| 2 | Invalid flags or flag combinations, for example `-p` with `--no-project`, `--file` with a command other than `record`, or `-i` on a command that makes no LLM pass |

**Other flags:**
- `--timings` prints a per-stage latency breakdown after a capture or `ask`.
- `--no-notify` suppresses notifications for one run; `behavior.notify = false` suppresses them always.
- `--overlay` applies `ui.overlay_exit` when the command finishes:
  - `notify`: a short flash, closed by any key
  - `pause`: waits for a key
  - `instant`: closes at once
  - `ask` always waits, unless the mode is `instant`.

## Projects and context

**How the project is chosen**, first match wins:

1. `-p <PROJECT>`. The repository's `.taskvoice.toml` is still read for tags, vocabulary and instructions.
2. The Git repository containing the current directory, when `behavior.auto_detect_repo` is on. The project is `project` from `.taskvoice.toml`, or the repository's directory name.
   - Worktrees of one repository share a project, because the name comes from the common Git directory.
3. The last repository a capture or the shell hook ran in (`last_repo`). This applies only to `toggle`, to the MCP server when a tool call gives neither `cwd` nor `project`, and to the MCP context resource.
4. No project (global).

**Turning it off.** `--no-project` turns off steps 2 and 3. Nothing is read from `.taskvoice.toml`, and everything is global. To make a single item global, use `g` in Review or `--global` on `add` / `note`.

**Scope.** Project scope includes subprojects: `paper` covers `paper` and `paper.icml`, but not `paper-private`.

**Name cleanup:**
- Project names keep letters, digits, `.` and `_`; runs of `-`, `/` and spaces become `-`.
- Tags are lowercased, and a leading `+` or `#` is removed.
- Taskwarrior's reserved words (such as `due` or `today`) are rejected as tags.

**Per-repository `.taskvoice.toml`.** Put this file at the root of a Git repository. Every key is optional:

```toml
project = "paper.icml26"
tags = ["research"]                   # added to every new task and finding from this repository
vocabulary = ["FlashAttention-3", "SwiGLU", "Muon"]   # added to the global vocabulary
finding_tag = "note"                  # overrides behavior.finding_tag here
sync_markdown = ".taskvoice/TASKS.md" # repo-local Markdown mirror of open tasks and findings
meetings_dir = ".taskvoice/meetings"  # repo-local directory for meeting summaries
# instructions = "Focus on benchmark numbers, regressions, and ablation action items"
```

- Unknown keys and invalid paths produce a warning, and malformed TOML is ignored with a warning.
- `sync_markdown` and `meetings_dir` must be relative paths inside the repository: no `..`, no symlinks, not inside `.git`.
- `sync_markdown` must end in `.md` or `.markdown`. It is rewritten after every command that changes tasks in that project. It refuses to overwrite a file that does not start with `# Taskvoice Context (`, and it is skipped when `-p` names a different project.

## Configuration

### Config file

| Situation | File used |
| --- | --- |
| `--config <PATH>` or `TASKVOICE_CONFIG` set | That file. It must exist |
| Otherwise | `$XDG_CONFIG_HOME/taskvoice/config.toml`, else `~/.config/taskvoice/config.toml` |
| No file there | Built-in defaults (`doctor` warns about this) |

[`config.example.toml`](config.example.toml) lists every key at its default, with a comment on each.

- A key taskvoice does not know is ignored, with a warning that names the closest real key:
  ```text
  ⚠ key `asr.timout_secs` (did you mean `asr.timeout_secs`?) in /path/config.toml is not a taskvoice setting and is ignored
  ```
- Warnings never show values.
- Config warnings go to stderr, except:
  - under `--json` and `status --oneline` they are not printed
  - for the hotkey worker they go to `worker.log`
  - `doctor` shows them in its Configuration row
- Invalid TOML is an error, and API keys are redacted from the message. An invalid `default_due_time` is also an error.

### API keys

Each endpoint looks up its key in this order:

1. `TASKVOICE_ASR_API_KEY` or `TASKVOICE_LLM_API_KEY`
2. The environment variable named by `api_key_env`
3. The literal `api_key` in the file

With none of these, requests are sent without authentication.

Prefer `api_key_env`. `init` stores a pasted key as `api_key`, in a file with mode 0600.

```toml
[asr]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
model = "gpt-4o-mini-transcribe"

[llm]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
model = "gpt-4o-mini"
```

### Custom instructions

Instructions steer the LLM pass that structures a capture or summarises a meeting. They come from three places, which are merged in this order with duplicates removed:

1. `[llm] instructions`
2. The repository's `instructions`
3. The per-run flag

```toml
[llm]
# instructions = "Keep task descriptions concise and tag GPU experiments with +gpu"
```

`TASKVOICE_LLM_INSTRUCTIONS` overrides the config value; set it to an empty string to clear it. You can also pass per-run focus guidance to any LLM structuring or meeting pass with `-i` / `--instructions` / `--focus "<text>"` (including `meeting reprocess`). The flag is accepted by bare `taskvoice`, `record`, `text`, `toggle`, `meeting`, `meeting reprocess` and `retry`.

### Settings reference

| Key | Default | Meaning |
| --- | --- | --- |
| `vocabulary` | `[]` | Domain terms sent to the ASR server as a prompt and to the LLM |
| `asr.base_url` | `http://127.0.0.1:8081/v1` | ASR endpoint base; `/audio/transcriptions` is appended |
| `asr.api_key_env` | unset | Name of the environment variable holding the ASR key |
| `asr.api_key` | unset | Literal ASR key |
| `asr.model` | `whisper-large-v3` | ASR model name |
| `asr.timeout_secs` | `60` | Base timeout (minimum 5). Each second of audio adds 1.5 s, up to 4 h of audio |
| `asr.language` | unset | Language hint such as `en`; unset lets the server detect it |
| `llm.base_url` | `http://127.0.0.1:8080/v1` | LLM endpoint base; `/chat/completions` is appended |
| `llm.api_key_env` | unset | Name of the environment variable holding the LLM key |
| `llm.api_key` | unset | Literal LLM key |
| `llm.model` | `qwen3` | Chat model name |
| `llm.timeout_secs` | `45` | Timeout (minimum 5) for structuring, `ask` and `digest --summarize` |
| `llm.reasoning_effort` | unset | Sent as `reasoning_effort` (for example `none`, `low`) |
| `llm.disable_thinking` | `false` | Sends `chat_template_kwargs.enable_thinking = false` |
| `llm.instructions` | unset | Standing instructions; see [Custom instructions](#custom-instructions) |
| `audio.device` | unset | Input device name; unset uses the system default |
| `audio.sample_rate` | `16000` | Sample rate in Hz; 1 to 7999 are raised to 8000 |
| `audio.max_duration_secs` | `600` | Longest single recording for `record`, `ask` and `toggle`; `0` means no limit. A recording that hits it stops and continues to Review, which notes the limit |
| `ui.animations` | `true` | Animated spinner and waveform |
| `ui.overlay_exit` | `notify` | `notify`, `pause` or `instant`; see `--overlay` |
| `ui.show_raw_commands` | `false` | Start Review with the raw `task` commands shown |
| `behavior.default_due_time` | `23:59:59` | Time given to due dates without a time (`HH:MM` or `HH:MM:SS`) |
| `behavior.auto_detect_repo` | `true` | Use the current Git repository as the project |
| `behavior.notify` | `true` | Desktop and Kitty notifications |
| `behavior.finding_tag` | `finding` | Tag that marks findings |
| `behavior.annotate_transcript` | `true` | Annotate captured items with the raw transcript when it differs from the description |
| `behavior.record_metrics` | `true` | Write stage timings to `perf.jsonl` |
| `behavior.attach_git_context` | `true` | Annotate findings with `git: <branch>@<sha>` inside a repository |
| `behavior.inbox_tag` | unset | Tag added to newly created todos and findings committed without review. That covers the hotkey worker, `--yes`, and LLM-fallback output even if you confirmed it in Review. It is never added by `add`, `note`, MCP tools, or to actions on existing tasks |
| `meeting.dir` | unset | Directory for meeting Markdown; `~` is expanded. Unset means `<state dir>/meetings` |
| `meeting.chunk_secs` | `120` | Target chunk length; minimum 15 |
| `meeting.max_duration_secs` | `14400` | Longest live meeting recording; `0` means no limit |
| `meeting.live_transcribe` | `true` | Transcribe chunks while recording |
| `meeting.keep_audio` | `false` | Keep chunk audio after transcription; failed chunks are always kept |
| `meeting.llm_timeout_secs` | `180` | Meeting summary timeout; the larger of this and `llm.timeout_secs` is used |

### Environment variables

An environment variable overrides the matching config key.
- Booleans accept `true`/`false`, `yes`/`no`, `on`/`off` and `1`/`0`.
- An unreadable value is ignored with an `ignoring NAME: expected …` warning.
- For variables marked "empty clears", an empty value removes the setting.

| Variable | Effect |
| --- | --- |
| `TASKVOICE_CONFIG` | Config file path (same as `--config`) |
| `TASKVOICE_STATE_DIR` | State directory |
| `TASKVOICE_TASK_BIN` | Taskwarrior binary. Otherwise `task` on `PATH`, then `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin` |
| `TASKVOICE_ASR_API_KEY` | ASR API key (highest precedence) |
| `TASKVOICE_ASR_API_KEY_ENV` | `asr.api_key_env` |
| `TASKVOICE_ASR_BASE_URL` | `asr.base_url` |
| `TASKVOICE_ASR_MODEL` | `asr.model` |
| `TASKVOICE_ASR_LANGUAGE` | `asr.language` |
| `TASKVOICE_ASR_TIMEOUT_SECS` | `asr.timeout_secs` |
| `TASKVOICE_LLM_API_KEY` | LLM API key (highest precedence) |
| `TASKVOICE_LLM_API_KEY_ENV` | `llm.api_key_env` |
| `TASKVOICE_LLM_BASE_URL` | `llm.base_url` |
| `TASKVOICE_LLM_MODEL` | `llm.model` |
| `TASKVOICE_LLM_TIMEOUT_SECS` | `llm.timeout_secs` |
| `TASKVOICE_LLM_REASONING_EFFORT` | `llm.reasoning_effort` |
| `TASKVOICE_LLM_DISABLE_THINKING` | `llm.disable_thinking` |
| `TASKVOICE_LLM_INSTRUCTIONS` | `llm.instructions` (empty clears) |
| `TASKVOICE_AUDIO_DEVICE` | `audio.device` |
| `TASKVOICE_AUDIO_SAMPLE_RATE` | `audio.sample_rate` |
| `TASKVOICE_AUDIO_MAX_DURATION_SECS` | `audio.max_duration_secs` |
| `TASKVOICE_UI_ANIMATIONS` | `ui.animations` |
| `TASKVOICE_UI_OVERLAY_EXIT` | `ui.overlay_exit` |
| `TASKVOICE_UI_SHOW_RAW_COMMANDS` | `ui.show_raw_commands` |
| `TASKVOICE_DEFAULT_DUE_TIME` | `behavior.default_due_time` |
| `TASKVOICE_AUTO_DETECT_REPO` | `behavior.auto_detect_repo` |
| `TASKVOICE_NOTIFY` | `behavior.notify` |
| `TASKVOICE_FINDING_TAG` | `behavior.finding_tag` |
| `TASKVOICE_ANNOTATE_TRANSCRIPT` | `behavior.annotate_transcript` |
| `TASKVOICE_RECORD_METRICS` | `behavior.record_metrics` |
| `TASKVOICE_ATTACH_GIT_CONTEXT` | `behavior.attach_git_context` |
| `TASKVOICE_INBOX_TAG` | `behavior.inbox_tag` (empty clears) |
| `TASKVOICE_VOCABULARY` | Comma-separated terms appended to `vocabulary` (duplicates ignored, case-insensitive) |
| `TASKVOICE_MEETING_DIR` | `meeting.dir` (empty clears) |
| `TASKVOICE_MEETING_CHUNK_SECS` | `meeting.chunk_secs` |
| `TASKVOICE_MEETING_MAX_DURATION_SECS` | `meeting.max_duration_secs` |
| `TASKVOICE_MEETING_LIVE_TRANSCRIBE` | `meeting.live_transcribe` |
| `TASKVOICE_MEETING_KEEP_AUDIO` | `meeting.keep_audio` |
| `TASKVOICE_MEETING_LLM_TIMEOUT_SECS` | `meeting.llm_timeout_secs` |
| `TASKVOICE_DOCTOR_SKIP_MIC` | Same as `doctor --skip-mic` |
| `TASKVOICE_WORKER_INSTRUCTIONS` | Internal: `toggle` uses it to pass `-i` text to its background worker. Do not set it yourself |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME` | Base directories for config, state and `kitty.conf` |
| `NO_COLOR` | Disable colour |
| `VISUAL`, `EDITOR` | Editor for Review's `e` key (default `vi`) |
| `TASKRC`, `TASKDATA` | Read by Taskwarrior itself; taskvoice passes them through to `task` |
| `KITTY_WINDOW_ID`, `TERM`, `TMUX` | Kitty detection; Kitty notifications are not used inside tmux |

## Data and privacy

### What leaves your machine

taskvoice sends data only to the two endpoints you configure. There is no other network traffic and no remote telemetry.

| Destination | What is sent |
| --- | --- |
| ASR endpoint | The audio, the model name, the language hint, and your vocabulary as a prompt. For meetings, the prompt also holds attendee names and the end of the previous chunk's transcript |
| LLM, captures | The transcript; the date and a 14-day calendar; the active project, finding tag, default tags and vocabulary; up to 25 project names and 30 tags; up to 15 open tasks (ID, description, due date); your instructions |
| LLM, `ask` | The question, plus up to 120 pending tasks, 40 recently completed tasks and 100 findings, with annotations |
| LLM, `digest --summarize` | Up to 40 completed-task and 40 finding descriptions |
| LLM, `meeting` | The full transcript, attendee names, bookmarks, instructions, and a snapshot of your tasks like the one sent for captures |
| `doctor` | One second of silence to the ASR endpoint and a short probe prompt to the LLM |

If both endpoints are local (the defaults), nothing leaves the machine.

### What is stored

Tasks are written only to Taskwarrior. taskvoice runs `task` with `rc.confirmation=no rc.bulk=0 rc.context=none`.

Its own files live in the state directory: `TASKVOICE_STATE_DIR`, else `$XDG_STATE_HOME/taskvoice`, else `~/.local/state/taskvoice`. Files are created with mode 0600 and directories with mode 0700.

| Path | Contents | Retention |
| --- | --- | --- |
| `history.jsonl` | Undo history: the committed items and their previous state | Newest 2000 lines; trimmed once it passes 2200 |
| `perf.jsonl` | Stage timings, models, token counts, project name. No transcript or task text | Trimmed to the last 5000 lines once larger than 2 MB. Off with `record_metrics = false` |
| `last_repo` | Path and project of the last repository used | Overwritten |
| `processing/<id>/` | A recording in flight: `audio.wav`, then `transcript.txt`, `meta.json`, `owner.lock` | Removed after commit or cancel. Moved to `failed/` on failure |
| `failed/` | Saved captures: `.wav`, `.txt` or `.items.json`, each with a `.meta.json` sidecar | Kept until a successful `retry` or `retry --drop` |
| `meeting_sessions/<id>/` | Meeting state, transcript, and chunk audio (if `keep_audio` is on, or the chunk failed) | Kept until `meeting delete` |
| `meetings/` | Meeting Markdown, when no other directory is configured | Kept |
| `worker.log` | Hotkey worker log. Keys, transcripts, task text and instructions are redacted | Capped at 256 KiB; the older half is dropped |
| `tmp/edit-*.toml` | Review editor drafts | Removed after editing. A draft that failed to parse is kept and deleted after 7 days, the next time the editor opens |
| `status_cooldown/` | Timestamps for `status --cooldown` | Not cleaned |
| `capture.pid`, `*.lock` | Hotkey state and locks | Small; not cleaned |

Other notes:
- With `annotate_transcript` on, the raw transcript is stored as a Taskwarrior annotation (`transcript: …`) when it differs from the description.
- Meeting Markdown includes the transcript.

## Reliability

**Recordings are saved before they are sent.** A microphone recording is written to `processing/` before transcription. If it is dropped as silent ("Nothing heard"), nothing is saved. If a failure or a stop happens before the commit, the capture moves to `failed/`:

| Failure | What `failed/` keeps | Stage |
| --- | --- | --- |
| ASR error | The audio | `asr` |
| LLM or Review error | The transcript | `review` |
| SIGTERM / SIGHUP | The recording | `interrupted` |
| Crash | The recording; `retry` picks it up from `processing/` | |
| All Taskwarrior writes fail | The transcript | `commit` |
| Only some Taskwarrior writes fail | The remaining items as `.items.json` | `commit_partial` |

`retry` resumes each saved capture at the right step: audio goes through transcription and Review, a transcript through structuring and Review, and saved items straight to Review. A spoken `ask` question whose transcription failed (stage `ask_asr`, listed as `[question]`) is asked again and answered, never turned into tasks, and is removed once answered. Files passed with `--file` are not copied, because the original stays on disk.

**HTTP:**
- Requests to ASR and LLM are tried up to 3 times on connection errors, 408, 429 and 5xx, with jittered backoff starting at 0.5 s.
- `Retry-After` is honoured up to 10 s.
- Retries stay within the request's overall timeout. The connect timeout is 5 s.

**LLM output.** Invalid JSON gets one repair request. If that also fails, the raw transcript is kept as a single todo.

**Taskwarrior and Git.** Every `task` call has a 60 s deadline. Git calls have a 5 s deadline.

**Concurrency.** Undo history, metrics, retries and the hotkey worker use lock files, so parallel runs (including the MCP server) do not corrupt state.

**Signals.** SIGTERM or SIGHUP stops a command cleanly and saves an in-flight recording. In the MCP server they cause a normal shutdown.

**Microphone loss.** If the microphone disconnects during a recording, the recording stops with a note and the audio captured so far is kept.

## MCP server

`taskvoice mcp` runs a JSON-RPC 2.0 MCP server on stdin/stdout. It supports protocol versions `2025-03-26` and `2024-11-05` and accepts batch requests.

Register it with any MCP client that launches stdio servers:
- command `taskvoice`
- argument `mcp`
- to pin a default project, add `-p <project>` before `mcp`

For Antigravity CLI, run `taskvoice install agy --apply`.

**Tools.** Arguments marked `*` are required.

| Tool | Arguments |
| --- | --- |
| `get_project_context` | `cwd`, `project`, `include_findings` |
| `list_todos` | `cwd`, `project`, `status` (`pending` / `completed` / `all`), `tag`, `limit` (1 to 500, default 50) |
| `search_findings` | `query`, `cwd`, `project`, `all_projects`, `limit` |
| `add_todo` | `description*`, `cwd`, `project` (`""` for global), `due`, `wait`, `priority`, `tags` |
| `log_finding` | `description*`, `cwd`, `project`, `tags` |
| `update_todo` | `id_or_uuid*`, `description`, `project`, `due`, `wait`, `priority` (`""` clears), `add_tags`, `remove_tags`, `annotate`, `any_project`, `cwd` |
| `complete_todo`, `start_todo`, `stop_todo` | `id_or_uuid*`, `any_project`, `cwd` |
| `snooze_todo` | `id_or_uuid*`, `wait*`, `any_project`, `cwd` |
| `list_projects_summary` | none |
| `list_meetings` | `query`, `cwd`, `project`, `all_projects`, `limit` (default 20) |
| `get_meeting` | `id` (default: latest), `cwd`, `project`, `all_projects`, `include_transcript` |

**Resource:** `taskvoice://context/current` (`text/markdown`), the same brief as `taskvoice context`.

**Behaviour:**
- A tool call without `cwd` or `project` uses `last_repo`.
- Changes to a task outside the active project are refused unless you pass `any_project: true`.
- Changes are recorded for `taskvoice undo` and update `sync_markdown`.
- Request lines over 1 MiB, or lines that are not valid UTF-8, get a `-32700` error, and the server keeps running.

## Troubleshooting

Start with `taskvoice doctor`. Most errors also end with a `hint:` line.

| Symptom | What to do |
| --- | --- |
| Connection refused to `127.0.0.1:8080` / `8081` | No config file was found, so the built-in local endpoints are in use. Run `taskvoice init`, or start your local server |
| 401 or 403 | The API key is missing or wrong. Check the variable named by `api_key_env`, or `TASKVOICE_*_API_KEY` |
| 404 | `base_url` must end in `/v1`. Also check the model name |
| Timeouts | Raise `asr.timeout_secs`, `llm.timeout_secs` or `meeting.llm_timeout_secs`. Long recordings already get extra ASR time |
| TLS errors | Use `http://` for a plain-HTTP local server, or fix the certificate |
| `task` not found | Install Taskwarrior, or set `TASKVOICE_TASK_BIN` to its path |
| "Cannot proceed without rc file" | Run `task` once to create `~/.taskrc` |
| "Nothing heard" | The recording was silent or shorter than 0.25 s. Check the input device and its level. On macOS, allow microphone access for your terminal under System Settings, Privacy & Security |
| No input device | Connect a microphone, set `audio.device`, or use `--file` / `text` |
| "refusing to … (pass --yes …)" | There is no terminal to review on, or `--json` is set. Add `--yes` |
| A key in `config.toml` seems ignored | Read the warning on stderr; it names the closest valid key |
| Hotkey does nothing or fails | `taskvoice doctor` shows the last error from `worker.log`. Check that the daemon's environment has your API key variable. Failed captures wait in `taskvoice retry --list` |
| LLM always falls back to the raw transcript | The model is not returning JSON. Try `llm.disable_thinking = true` or `llm.reasoning_effort = "none"` with reasoning models, or use a different model |

## Limits and known gaps

- **Undo** reverts the newest batch globally, not per project. Undo history entries written before prior state was recorded are reported as "not reverted".
- **No up-front `--yes` check for `meeting`.** Run without a terminal, it records or transcribes, saves the summary, and only then refuses to commit tasks.
- **A failed spoken `ask`** is saved in `failed/` with stage `ask_asr`, and `taskvoice retry` asks it again in the project saved with it. Whether it was asked with `--all` is not saved, so the retried question is scoped to that project.
- **Taskwarrior context ignored.** Taskwarrior's active context is ignored (`rc.context=none`). Scoping comes from the project only.
- **`--file` sends audio in one request,** except WAV files in `meeting`, so very long compressed files depend on the ASR server's limits.
- **Notifications** need Kitty, `osascript` (macOS) or `notify-send` (Linux). Failures are silent.
- **Untested platforms.** The CI workflow builds and tests on Ubuntu and macOS only. On other systems the in-flight capture locks are not used.
- **Not cleaned up automatically:** `status_cooldown/`, `failed/`, `meeting_sessions/` and meeting Markdown stay until you remove them (`retry --drop`, `meeting delete`).

## Development

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

CI runs these on Ubuntu and macOS, checks the build on Rust 1.89, and runs `cargo deny`.

## License

MIT — see [LICENSE](LICENSE).
