# Hotkey, Kitty and shell

For power users who want to capture from anywhere: bind a global hotkey, open taskvoice in a Kitty overlay, add shell aliases and a prompt reminder, and control desktop notifications.

Each `taskvoice install TARGET` command prints a snippet for you to paste. Run it again whenever you want the current version; the examples below show one line each.

## Global hotkey

`taskvoice toggle` starts a capture in the background, and the next `toggle` stops it. taskvoice then transcribes, structures and commits the capture **without review**.

- Desktop notifications tell you when recording starts (with the project), when it stops, what was saved, and what went wrong.
- `taskvoice undo` reverts the capture. Undo reverts the newest change first, across all projects, so run it soon, or check first with `taskvoice undo --dry-run`.
- The project is the Git repository of the directory `toggle` runs in. Hotkey daemons usually run outside any repository, so it then falls back to the last repository you used ([How the project is chosen](projects.md#how-the-project-is-chosen)). The [shell hook](#shell-aliases-and-the-repository-hook) keeps that up to date as you `cd`.
- New tasks and findings get your `behavior.inbox_tag`, if you set one, because nobody reviewed them ([Captures without review](capture.md#captures-without-review)).
- A silent recording sends a "Nothing heard" notification and saves nothing.
- A recording that reaches `audio.max_duration_secs` stops and is committed like any other.
- `taskvoice toggle -i TEXT` adds instructions to the capture that this press starts.

### Set up the hotkey

1. Print the bindings for your platform:

   ```bash
   taskvoice install hotkey
   ```

   On macOS it shows skhd and Hammerspoon bindings, on Linux Hyprland and Sway/i3 bindings, and on other systems all of them. Each binding calls taskvoice by its absolute path, because hotkey daemons do not use your shell's `PATH`.

   Example output (the skhd line on macOS):

   ```text
   cmd + shift - v : /Users/you/.cargo/bin/taskvoice toggle
   ```

2. Copy the binding into your hotkey tool's config file and reload the tool.
3. Give the daemon the environment taskvoice needs. Hotkey daemons do not read your shell's startup files:
   - If your API keys come from environment variables (the one named by `api_key_env`, or `TASKVOICE_ASR_API_KEY` and `TASKVOICE_LLM_API_KEY`), set them in the daemon's own environment. See [API keys](configuration.md#api-keys).
   - Do the same for `TASKVOICE_TASK_BIN` if you use it.
4. Optional: set up the [shell hook](#shell-aliases-and-the-repository-hook), so hotkey captures go to the repository you last worked in.
5. Press the hotkey, speak, and press it again.

Failed hotkey captures are saved for `taskvoice retry` ([When something fails](undo-and-retry.md#when-something-fails)). `taskvoice doctor` shows the last error the hotkey worker logged.

## Kitty overlay

In the [Kitty](https://sw.kovidgoyal.net/kitty/) terminal, a key can open taskvoice in an overlay on top of the current window. The overlay starts in that window's directory, so captures go to that window's repository.

1. Print the mappings:

   ```bash
   taskvoice install kitty
   ```

   There are three: capture, capture with no project, and ask. One of them, as printed:

   ```text
   map ctrl+shift+v launch --type=overlay --cwd=current taskvoice --overlay
   ```

2. Add them to your `kitty.conf`, or let taskvoice append them:

   ```bash
   taskvoice install kitty --apply
   ```

   This appends to `$XDG_CONFIG_HOME/kitty/kitty.conf` (by default `~/.config/kitty/kitty.conf`). It does nothing if the file already has a taskvoice overlay mapping. `taskvoice init` offers the same step when you run it inside Kitty.
3. Reload Kitty's configuration.

`--overlay` makes taskvoice close the overlay according to `ui.overlay_exit` after a successful capture, question or meeting:

| `ui.overlay_exit` | After success |
| --- | --- |
| `notify` (default) | Closes after a short moment, or at once when you press a key |
| `pause` | Waits for a key |
| `instant` | Closes at once |

- `ask` waits for a key so you can read the answer, unless the mode is `instant`.
- After an error or a silent recording, the overlay stays open until you press a key, and a notification is sent.

## Shell aliases and the repository hook

1. Print the snippet:

   ```bash
   taskvoice install shell
   ```

   It contains short aliases, such as `alias tv='taskvoice'`, and a hook function that records the Git repository you are in as the last repository used.
2. Paste it into `~/.zshrc` or `~/.bashrc`.
3. Register the hook: the end of the snippet has one line for zsh and one for bash. Uncomment the line for your shell.
4. Optional: for a reminder when you enter a repository, uncomment the `taskvoice status --oneline --cooldown 60m` line inside the hook, or call that command from your prompt.
5. Open a new shell.

The reminder prints one line, at most once per cooldown per project, and nothing when there is nothing to do. Output in a fresh sandbox repository:

```text
[paper] 4 ready
```

[Daily commands](daily-use.md) explains what the counts mean.

## Desktop notifications

taskvoice sends a notification:

- when it commits something or saves a meeting summary: captures, `add`, `note`, `done`, meetings (including `--no-tasks` or zero proposed items) and hotkey captures;
- when a hotkey recording starts or stops, fails, or was silent;
- under `--overlay`, when a command fails or a recording was silent.

| Where you are | How it notifies |
| --- | --- |
| In a Kitty window, not under tmux | Kitty's own notifications |
| Elsewhere on macOS | `osascript` |
| Elsewhere on Linux | `notify-send` |
| Other systems | No notifications |

- A missing or failing notifier is ignored silently.
- `--no-notify` turns notifications off for one run. `behavior.notify = false` in your config turns them off for good ([Configuration](configuration.md)).
- Notifications show task text, and your system may keep them in its notification history ([Privacy and your data](privacy.md)).

## Coding agents

`taskvoice install agy` prints the command that registers taskvoice with the Antigravity CLI, and `--apply` runs it. That and other agents are covered in [Connect your agent](coding-agents.md#connect-your-agent).

Next: [How taskvoice picks a project](projects.md) · [Daily commands](daily-use.md) · [Share tasks with your coding agent](coding-agents.md)
