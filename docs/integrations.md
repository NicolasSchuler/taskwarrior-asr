# Hotkey, terminals and shell

Choose how to start a capture from your keyboard and where to see the result.

| I want to… | Use |
| --- | --- |
| Review changes in the current terminal directory | [Kitty overlay](#kitty-overlay), or [tmux, Zellij or WezTerm](#tmux-zellij-and-wezterm) |
| Capture from any app, in the background | [Global hotkey](#global-hotkey) |
| Capture on my phone and review at my desk | [Phone recordings](#phone-recordings) |
| Remember the last repository and see a reminder | [Shell hook](#shell-aliases-and-the-repository-hook) |
| See a repository's open tasks in my prompt or status bar | [Prompt and status bar](#show-tasks-in-your-prompt-or-status-bar) |
| Track time when I start and stop tasks | [Timewarrior](#track-time-with-timewarrior) |
| Run custom validation or rules when tasks are saved | [Taskwarrior hooks](#customize-saves-with-taskwarrior-hooks) |
| Complete commands with <kbd>Tab</kbd> and read man pages | [Tab completion and man pages](#tab-completion-and-man-pages) |
| Change what appears on my desktop | [Notifications](#desktop-notifications) |

`taskvoice install` lists what it can set up. `taskvoice install TARGET` prints one setup, such as `kitty` or `shell`, for you to add. Only `kitty`, `skill` and the [coding agents](coding-agents.md#connect-your-agent) (except `zed`, which prints its settings entry) can write it for you, with `--apply`.

## Global hotkey

Press the key to start recording in the background, and press it again to stop and save. It runs `taskvoice toggle`.

> **New tasks and findings are saved at once, without Review.** Changes to existing tasks (done, edit, note, start, stop) wait in [the inbox](capture.md#review-captures-later-the-inbox), so a misheard word never closes a task. So does anything taskvoice could not save. Open what waits with `taskvoice inbox`.

| To… | Use |
| --- | --- |
| Save nothing before Review | `behavior.hotkey_inbox = true` in your [config](configuration.md), or `taskvoice toggle --inbox` for one capture |
| Save everything at once, changes included | `taskvoice toggle --no-inbox` |
| Give one capture extra instructions | `taskvoice toggle -i TEXT` when you start it |

- Notifications say when recording starts (with the project) and stops, then what was saved, what waits and what went wrong. If something failed, they first say what is safe and which command opens it.
- To reverse a capture, [preview undo](undo-and-retry.md#preview-and-undo) with `taskvoice undo --dry-run` first. Undo leaves what waits in the inbox alone.
- The project is the Git repository of the directory `toggle` runs in. Hotkey tools usually run outside any repository, so it then falls back to the last repository you used ([How the project is chosen](projects.md#how-the-project-is-chosen)). The [shell hook](#shell-aliases-and-the-repository-hook) keeps that up to date as you `cd`.
- New tasks and findings get your `behavior.inbox_tag`, if you set one ([Captures without review](capture.md#captures-without-review)).
- A silent recording sends a "Nothing heard" notification and saves nothing.
- A recording that reaches `audio.max_duration_secs` stops and is saved like any other.
- When the language model cannot sort the words into tasks, nothing is saved and the words wait in the inbox. `taskvoice toggle --allow-fallback` saves them as one task instead ([details](capture.md#when-the-llm-cannot-structure-a-capture)).

### Set up the hotkey

1. List the tools that can listen for the key on your system.

   ```bash
   taskvoice install hotkey
   ```

   - **macOS:** `shortcuts` (the Shortcuts app), `raycast` (also takes typed text for `taskvoice add`), `skhd`, `hammerspoon` and `karabiner`. The recipes use <kbd>Ctrl</kbd>+<kbd>Option</kbd>+<kbd>Cmd</kbd>+<kbd>V</kbd>.
   - **Linux:** `gnome`, `kde`, `hyprland` and `sway` (also for i3). The recipes use <kbd>Super</kbd>+<kbd>Shift</kbd>+<kbd>V</kbd>.

2. Print the recipe for yours, for example `skhd`. It says where the text goes.

   ```bash
   taskvoice install hotkey --tool skhd
   ```

   A recipe calls taskvoice by its absolute path, because hotkey tools do not use your shell's `PATH`. The recipes follow each tool's documentation ([skhd](https://github.com/koekeishiya/skhd), [Hammerspoon](https://www.hammerspoon.org/docs/hs.hotkey.html), [Raycast](https://github.com/raycast/script-commands/blob/master/documentation/ARGUMENTS.md), [Karabiner](https://karabiner-elements.pqrs.org/docs/json/complex-modifications-manipulator-definition/to/shell-command/), [Hyprland](https://wiki.hypr.land/configuring/core/binds/)); **the project has not tried them with the real tools**.

3. Add the recipe to your tool and reload the tool.
4. Give the tool the environment taskvoice needs. Hotkey tools may not read your shell’s startup files.
   - If your API keys come from environment variables (the one named by `api_key_env`, or `TASKVOICE_ASR_API_KEY` and `TASKVOICE_LLM_API_KEY`), set them in the tool's own environment. See [API keys](configuration.md#api-keys).
   - Do the same for `TASKVOICE_TASK_BIN` if you use it.
5. Optional: set up the [shell hook](#shell-aliases-and-the-repository-hook), so hotkey captures go to the repository you last worked in.
6. Press the hotkey, speak, and press it again.

If a hotkey capture fails, check `taskvoice inbox --list` before repeating it ([When something fails](undo-and-retry.md#when-something-fails)). `taskvoice doctor` shows the last error.

### Hold to talk

For push-to-talk, bind `taskvoice toggle --start` to the key going down and `taskvoice toggle --stop` to it going up. Both are safe to repeat: `--start` leaves a running recording alone (`already_recording`), and `--stop` without a recording does nothing (`not_recording`). If the key-up arrives before the key-down's `--start` got going, that `--start` records nothing.

Hammerspoon and Karabiner-Elements can run a command when a key is released. For example in Hammerspoon (with taskvoice's absolute path, as `taskvoice install hotkey --tool hammerspoon` prints it):

```lua
local tv = "/opt/homebrew/bin/taskvoice"
hs.hotkey.bind({"ctrl", "alt", "cmd"}, "V",
  function() hs.task.new(tv, nil, {"toggle", "--start"}):start() end,
  function() hs.task.new(tv, nil, {"toggle", "--stop"}):start() end)
```

In Karabiner-Elements, put the `--start` command in `to` and the `--stop` command in `to_after_key_up`. The project has not tried these with the real tools.

### Show the recording in a status bar

`taskvoice status --json` has a `recording` object: `{"active": false}`, or while a hotkey recording runs `active`, its `project`, `since` (when it started) and `mic_open`. `status --oneline` starts with `● recording` then.

To react at once instead of polling, set `behavior.on_event` in [your config file](configuration.md) to a command. taskvoice runs it, without a shell and without waiting for it, when a recording starts or stops, when a capture is saved or fails, and when one is queued in [the inbox](capture.md#review-captures-later-the-inbox), with these variables:

| Variable | Value |
| --- | --- |
| `TASKVOICE_EVENT` | `recording_started`, `recording_stopped`, `committed`, `failed` or `queued` |
| `TASKVOICE_PROJECT` | The capture's project, empty when it has none |
| `TASKVOICE_COUNT` | For `committed`, how many changes were saved. For `queued`, how many proposals wait (0 while the words are not sorted into tasks) or how many recordings an import queued. Empty for the other events |
| `TASKVOICE_SOURCE` | `hotkey`, `voice` (`taskvoice` or `record`), `text`, `retry`, `inbox`, `import` or `agent` |

```toml
[behavior]
on_event = ["sketchybar", "--trigger", "taskvoice"]
```

The command gets nothing else from taskvoice: never task text, your words or an error message, and none of the other `TASKVOICE_*` variables of the environment taskvoice runs in ([privacy](privacy.md#your-event-command)). A command that is missing, slow or fails changes nothing about the capture. A silent recording sends only the two recording events. When the hotkey saves new tasks and queues the rest, you get one `committed` event, which counts only what was saved.

## Kitty overlay

In the [Kitty](https://sw.kovidgoyal.net/kitty/) terminal, a key can open taskvoice in an overlay on top of the current window. The overlay starts in that window's directory, so captures go to that window's repository.

1. Preview the mappings: <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>D</kbd> to capture, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Alt</kbd>+<kbd>D</kbd> to capture without the repository's project, and <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>I</kbd> to ask a question. Kitty's default configuration leaves these keys free on macOS and Linux.

   ```bash
   taskvoice install kitty
   ```

2. Add the mappings you want to `kitty.conf`, or use the following command to append them automatically.

   ```bash
   taskvoice install kitty --apply
   ```

   This appends to `$XDG_CONFIG_HOME/kitty/kitty.conf` (by default `~/.config/kitty/kitty.conf`). It reads that file and the files it includes, and skips any key you already mapped (also as the start of a sequence, with `kitty_mod` taken into account). It names each skipped key with the line that maps it and shows the line to add for another key. It does nothing if a taskvoice overlay mapping exists already. `taskvoice init` offers the same step when you run it inside Kitty.
3. Kitty reloads `kitty.conf` by itself when the file existed at its start (`auto_reload_config`). Otherwise reload it with <kbd>Ctrl</kbd>+<kbd>Cmd</kbd>+<kbd>,</kbd> on macOS or <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>F5</kbd> elsewhere.

> **Set up the overlay with an earlier taskvoice?** Earlier versions suggested <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>V</kbd> and <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>A</kbd>, which are Kitty's paste and the start of its background-opacity keys. taskvoice never rewrites your `kitty.conf`. `taskvoice install kitty --apply` and `taskvoice doctor` name the lines that still use those keys. Change `ctrl+shift+v` to `ctrl+shift+d` and `ctrl+shift+a` to `ctrl+shift+i` on them, then reload Kitty.

`--overlay` makes taskvoice close the overlay according to `ui.overlay_exit` after a successful capture, question or meeting.

| `ui.overlay_exit` | After success |
| --- | --- |
| `notify` (default) | Closes after a short moment, or at once when you press a key |
| `pause` | Waits for a key |
| `instant` | Closes at once |

- `ask` waits for a key so you can read the answer, unless the mode is `instant`.
- After an error or a silent recording, the overlay stays open until you press a key, and a notification is sent. The overlay shows the whole error; the notification never quotes a task or your words ([privacy](privacy.md#notifications)).

## tmux, Zellij and WezTerm

The same overlay works in other terminals: each binding opens `taskvoice --overlay` over the current pane, so captures go to that pane's repository. Each command prints a binding to add to your configuration.

| Terminal | Command | Key | Tested |
| --- | --- | --- | --- |
| tmux | `taskvoice install tmux` | prefix <kbd>V</kbd>, a popup in the pane's directory | Loaded into tmux 3.8; the popup starts in the pane's directory |
| Zellij | `taskvoice install zellij` | <kbd>Alt</kbd>+<kbd>D</kbd>, a floating pane that closes when taskvoice exits | `zellij setup --check` accepts it (0.46); whether the pane starts in the focused pane's directory is **not tested** |
| WezTerm | `taskvoice install wezterm` | <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>D</kbd>, a split below the current pane | **Not tested**; WezTerm uses the pane's directory when it knows it ([SpawnCommand](https://wezterm.org/config/lua/SpawnCommand.html)) |

`ui.overlay_exit` applies as in Kitty. Notifications come from the OS notifier, as outside Kitty.

## Shell aliases and the repository hook

The shell setup adds short aliases and a hook that records the Git repository you are in as the last one used, so [hotkey captures](#global-hotkey) and agents started elsewhere go to it.

1. Load it from your shell's startup file. Each line prints a setup that is active once loaded.

   | Shell | Add this line | Tested |
   | --- | --- | --- |
   | zsh | `eval "$(taskvoice install shell --shell zsh)"` in `~/.zshrc` | Yes |
   | bash | `eval "$(taskvoice install shell --shell bash)"` in `~/.bashrc` | Yes |
   | fish | `taskvoice install shell --shell fish \| source` in `~/.config/fish/config.fish` | **Not tested** |
   | nushell | Save the output once: `taskvoice install shell --shell nu \| save --force ($nu.user-autoload-dirs \| first \| path join taskvoice.nu)` (create the folder with `mkdir ($nu.user-autoload-dirs \| first)`) | **Not tested** |

   "Tested" means the project's tests run the hook in that shell and check that taskvoice then finds the repository.
2. Open a new shell.

The aliases are `tv` (taskvoice), `tvt` (`text`), `tvd` (`today`), `tvn` (`note`), `tva` (`ask`), `tvf` (`findings`) and `tvu` (`undo`). Each is defined only when no command of that name exists, so the `tv` of the television fuzzy finder, for example, stays as it is; nushell leaves `tv` out.

Without `--shell`, `taskvoice install shell` prints the zsh and bash setup to paste instead, with the line that registers the hook left for you to uncomment.

For a reminder when you enter a repository, uncomment the `taskvoice status --oneline --cooldown 60m` line inside the hook (for nushell, add it to the hook), or call that command from your prompt. The reminder prints one line, at most once per cooldown per project, and nothing when there is nothing to do. Here’s a reminder from a fresh demo repository.

```text
[paper] 4 open
```

[Daily commands](daily-use.md) explains what the counts mean.

## Show tasks in your prompt or status bar

`taskvoice status --oneline` prints one line for the repository of the directory it runs in, such as `[paper] ▶ 1 active · 1 overdue · 4 open`, and starts with `● recording` while a [hotkey recording](#show-the-recording-in-a-status-bar) runs. It has no colors when its output goes to another program. It asks Taskwarrior once each time it runs, so let the tool run it when the prompt or bar is drawn rather than every second. Leave out `--cooldown` here: it is for the shell hook's one-time reminder and makes the line disappear.

These recipes follow each tool's documentation. Starship and tmux were tried in a sandbox; the Claude Code recipe was tried by giving the command the input Claude Code documents, not inside Claude Code.

**[Starship](https://starship.rs/config/#custom-commands)** (tried with Starship 1.28). Add a custom module to `~/.config/starship.toml`. `require_repo` shows it only inside a Git repository; `when = true` is needed as well, because `require_repo` alone does not show a module.

```toml
[custom.taskvoice]
description = "Open tasks of this repository (taskvoice)"
command = "taskvoice status --oneline"
when = true
require_repo = true
format = "[$output]($style) "
style = "yellow"
```

Starship places custom modules where `$custom` (or `${custom.taskvoice}`) appears in your `format`, which by default includes them.

**[tmux](https://man.openbsd.org/tmux#FORMATS)** (tried with tmux 3.8). Add a line to `~/.tmux.conf`. `#()` runs the command, and `#{pane_current_path}` makes it run in the current pane's directory. tmux runs it with its own environment, so `taskvoice` and `task` must be on the `PATH` the tmux server started with.

```text
set -g status-right '#(cd "#{pane_current_path}" && taskvoice status --oneline)'
```

tmux runs it again every `status-interval` seconds (15 by default).

**[Claude Code status line](https://code.claude.com/docs/en/statusline)** (not tried inside Claude Code). Claude Code passes the session's working directory as `workspace.current_dir` in JSON on standard input. This setting in `~/.claude/settings.json` reads it with [jq](https://jqlang.org/) and shows the line under the prompt:

```json
{
  "statusLine": {
    "type": "command",
    "command": "cd \"$(jq -r .workspace.current_dir)\" && taskvoice status --oneline"
  }
}
```

Claude Code runs it again when a new answer arrives. To refresh it on a timer as well, add `"refreshInterval"` with a number of seconds.

## Track time with Timewarrior

[Timewarrior](https://timewarrior.net/docs/taskwarrior/) tracks time through a Taskwarrior hook, `on-modify.timewarrior`, which comes with Timewarrior. Taskwarrior runs its hooks for every change taskvoice makes, so once the hook is installed, time tracking follows taskvoice too:

- Starting a task (<kbd>s</kbd> in [Today and Triage](keys.md#today), a `START` item in Review, or the MCP tool `start_todo`) starts tracking, with the task's description, project and tags as Timewarrior tags.
- Stopping it, completing it or hiding it with <kbd>w</kbd> in Today stops tracking.

1. Install the hook as [Timewarrior's guide](https://timewarrior.net/docs/taskwarrior/) describes: copy `on-modify.timewarrior` into Taskwarrior's hook folder (usually `~/.task/hooks`) and make it executable.
2. Check it. The "Timewarrior hook" row of `taskvoice doctor --all` says whether the hook is in Taskwarrior's hook folder (`hooks.location`, or `hooks` inside the data folder) and whether Taskwarrior will run it. taskvoice looks for the file and never runs it.

## Customize saves with Taskwarrior hooks

Because taskvoice writes through `task`, Taskwarrior’s own `on-add`, `on-modify` and `on-exit` hooks run on every saved task and finding. Use them for custom validation, automatic tagging or post-save sync without needing a separate taskvoice plugin. New tasks and their notes arrive together in one `task import`, so `on-add` hooks see the full task; if a hook modifies a field or refuses a save, taskvoice reports it on the receipt ([If Taskwarrior reports an error](undo-and-retry.md#if-taskwarrior-reports-an-error)).

   ```bash
   taskvoice doctor --all --skip-mic --skip-asr --skip-llm
   ```

When tried by hand with a stand-in hook in place of Timewarrior's, the hook saw the start from `start_todo` and the completion from `taskvoice done`. taskvoice has not been tried with Timewarrior itself.

## Tab completion and man pages

Homebrew, the `.deb` and `.rpm` packages and Nix install tab completion for bash, zsh and fish, and a man page for every command, such as `man taskvoice` and `man taskvoice-meeting`. The release tarballs carry the same files in `completions/` and `man/man1/`.

If you installed with Cargo or from a tarball, set them up yourself.

1. Save the completion script for your shell.

   **zsh**

   ```bash
   mkdir -p ~/.zfunc && taskvoice completions zsh > ~/.zfunc/_taskvoice
   ```

   Then add `fpath=(~/.zfunc $fpath)` to `~/.zshrc`, before the line that runs `compinit`.

   **bash** (needs the bash-completion package)

   ```bash
   mkdir -p ~/.local/share/bash-completion/completions && taskvoice completions bash > ~/.local/share/bash-completion/completions/taskvoice
   ```

   **fish**

   ```bash
   taskvoice completions fish > ~/.config/fish/completions/taskvoice.fish
   ```

   `taskvoice completions --help` also lists Elvish and PowerShell.
2. Optional: write the man pages.

   ```bash
   taskvoice man --dir ~/.local/share/man/man1
   ```

   `man` finds them when `~/.local/bin` is on your `PATH`. Otherwise, add `~/.local/share/man` to `MANPATH`.
3. Open a new shell.

The scripts and pages come from the installed version, so generate them again after an upgrade.

## Phone recordings

taskvoice does not run on a phone. Three routes reach it from one; **the project has not tried them with the real apps.**

### Import recordings from a synced folder

Record on the phone, let a sync tool you already use (iCloud Drive, Syncthing, Nextcloud) put the files in a folder on your computer, and queue the new ones in [the inbox](capture.md#review-captures-later-the-inbox):

```bash
taskvoice import ~/Sync/voice-memos
```

- Each new recording (WAV, M4A, MP3, AAC, FLAC, Ogg, Opus, WebM, CAF, AMR, 3GP or AIFF) goes to your speech server, and its words wait in the inbox. When you open one with `taskvoice inbox`, the language model sorts it into tasks and Review shows them. Nothing changes your tasks before you confirm.
- The folder is only read: no file is moved, renamed or deleted. Remove recordings yourself once you reviewed them.
- Each file is imported once. taskvoice knows a file by its contents, so a file synced again or renamed is not imported twice ([`imported.json`](privacy.md#what-is-stored-on-your-machine)).
- A file that may still be syncing waits for the next import: a temporary or hidden name (`memo.m4a.part`, `.memo.m4a.icloud`), an empty file, or one changed less than 15 seconds ago. A recording the server could not transcribe is tried again next time, and the import exits with code 1.
- Symbolic links, pipes and subfolders are not followed. Files above 25 MiB are left alone, and so is a WAV file longer than two hours; transcribe those with `taskvoice record --file` or `taskvoice meeting --file`.
- The captures get the project of `-p PROJECT`, or none: never the repository of the directory you run the command in. Relative dates such as "tomorrow" count from the file's modification time, usually when you recorded it.
- Only one import runs at a time. To import regularly, run it from cron, a launchd agent or a systemd timer. `--json` reports what was imported, skipped or failed ([scripting](scripting.md#json-output)).

On an iPhone, a shortcut with the actions **Record Audio** and **Save File** (to a folder in iCloud Drive, with "Ask Where to Save" off) does the recording; add it to the Home Screen or the Action button. On the Mac, that folder is under `~/Library/Mobile Documents/com~apple~CloudDocs/`. Keep it downloaded (Finder: **Keep Downloaded**), or files stay `.icloud` placeholders that wait. On Android, any recorder that saves into a Syncthing folder works the same way.

### Send typed or dictated words over SSH

The iOS Shortcuts actions **Dictate Text** and **Run Script Over SSH** can send words to your computer, where `taskvoice text` sorts them into tasks. Pass the dictated text as the action's input, which reaches the command on standard input, so quotes in what you said cannot break the command. Without a terminal there is no Review, so the command needs `--yes` and saves at once; set `behavior.inbox_tag` to find these tasks later ([Captures without review](capture.md#captures-without-review)). SSH sessions often do not use your shell's `PATH`, so call taskvoice by its absolute path:

```bash
/opt/homebrew/bin/taskvoice text --yes -p home
```

### Use a Taskwarrior app on the phone

Taskwarrior 3 syncs through a TaskChampion sync server. Phone apps that sync with it (Taskchamp on iOS, TaskSquire and TaskStrider on Android) add tasks to the same task list that taskvoice reads, without taskvoice. Give them a tag such as `+inbox` to triage them later with `taskvoice triage`.

## Desktop notifications

Notifications name the project and say what kind of change was saved with its task number, never the task text ([why](privacy.md#notifications)); `behavior.notify_task_text = true` shows the descriptions too. Use `--no-notify` for one run or set `behavior.notify = false` in your [config](configuration.md) to turn them off.

taskvoice sends a notification when it has saved a capture or a meeting summary (also with `--no-tasks`). The hotkey also reports starts, stops, failures and silence. With `--overlay` you’ll hear about failed commands and silent recordings.

| Where you are | How it notifies |
| --- | --- |
| In a Kitty window, not under tmux | Kitty's own notifications |
| Elsewhere on macOS | `osascript` |
| Elsewhere on Linux | `notify-send` |

If a notifier is missing or fails, taskvoice continues silently. To check, run `taskvoice doctor --notify`: it sends one test notification and says which notifier took it, or why none could be sent. On macOS, `osascript` notifications appear under Script Editor in System Settings → Notifications, where they may need to be allowed first.

## Coding agents

`taskvoice install claude`, `codex`, `gemini`, `agy`, `cursor`, `vscode`, `claude-desktop` and `zed` register taskvoice's MCP server with a coding agent. See [Connect your agent](coding-agents.md#connect-your-agent).

`taskvoice doctor --all` lists the agents whose configuration registers taskvoice's MCP server in its Integrations row. It reads the user-level files of Claude Code (`~/.claude.json`, for all projects or one), Codex (`~/.codex/config.toml`, or `$CODEX_HOME`), Gemini CLI (`~/.gemini/settings.json`), Antigravity (`~/.gemini/config/mcp_config.json`), Cursor (`~/.cursor/mcp.json`), VS Code (`~/.copilot/mcp-config.json` or `$COPILOT_HOME`, and its older user `mcp.json`), Claude Desktop and Zed (`~/.config/zed/settings.json`). A server counts when it is named `taskvoice` or its command is `taskvoice`. A project's own `.mcp.json` is not read. Kitty keys and agents are optional, so having none is never a problem.

Next: [How taskvoice picks a project](projects.md) · [Daily commands](daily-use.md) · [Share tasks with your coding agent](coding-agents.md)
