# Capture and review

For daily users: capture tasks and findings by voice, typed text or an audio file, and approve them on the Review screen.

## How a capture works

1. **Record or type.** `taskvoice` opens the microphone at once and shows a live waveform. You can also type the text or pass an audio file.
2. **Transcribe.** The recording goes to your speech-to-text server, with your vocabulary as a spelling hint ([Configuration](configuration.md)). Typed text skips this step.
3. **Structure.** The transcript goes to your LLM server with a snapshot of your open tasks, and the LLM proposes items.
4. **Review.** You check the proposed items on the [Review screen](#the-review-screen), change them if needed, and confirm.
5. **Commit.** taskvoice writes the items to Taskwarrior with the `task` command, prints a receipt, and records the change so `taskvoice undo` can revert it ([Undo changes and recover failed captures](undo-and-retry.md)).

The receipt lists what changed. Example output:

```text
✓ done #3  Rerun the baseline on the new data split
◆ logged (+finding)  The new data split drops accuracy by 2 points.  proj:paper
  undo: taskvoice undo · 2.9s
```

Items go to the project of the Git repository you are in ([How the project is chosen](projects.md#how-the-project-is-chosen)). What each server receives is listed in [Privacy and your data](privacy.md).

### What a capture can propose

- **New tasks.**
- **Findings:** notes worth keeping, stored as completed tasks tagged `+finding` by default (see the [glossary](README.md)).
- **Changes to an existing open task:** complete it (optionally with a closing note), update it (description, project, due date, wait date, priority, extra tags), annotate it, start it, or stop it.

A capture never deletes or snoozes a task. To defer one ("push the review to next week"), it proposes an update that sets the task's wait date. You can delete tasks only in `taskvoice today` or `taskvoice triage`: press <kbd>x</kbd>, then <kbd>y</kbd> ([Keyboard reference](keys.md)).

## Capture from the microphone

1. Go to a directory inside your Git repository. `YOUR_REPO` is its path:

   ```bash
   cd YOUR_REPO
   ```

2. Start recording (the same as `taskvoice record`):

   ```bash
   taskvoice
   ```

3. Speak.
4. Optional: press <kbd>Space</kbd> to pause, and again to resume.
5. Press <kbd>Enter</kbd> to stop. taskvoice transcribes and structures the recording.
6. Check the items on the Review screen and press <kbd>Enter</kbd> to commit them.

Good to know:

- If the recording is silent or too short, taskvoice prints "Nothing heard" and saves nothing. See [Troubleshooting](troubleshooting.md).
- A recording stops on its own after `audio.max_duration_secs` seconds (default 600; `0` means no limit) and goes on to Review with a warning. Hotkey captures that hit the limit are committed directly.
- A microphone capture is saved to the state directory before it is sent (when the state directory is writable), so a failed transcription or commit does not lose it. See [When something fails](undo-and-retry.md#when-something-fails).

## Capture typed or piped text

```bash
taskvoice text "rerun the ablation; lr=1e-2 diverged on fp16"
```

Typed text skips transcription; everything else works the same. Without text arguments, `taskvoice text` reads piped input:

```bash
echo "fix the flaky test" | taskvoice text --yes
```

Piped input leaves no terminal for Review, so it needs `--yes`, which commits without review ([Captures without review](#captures-without-review), [Scripting](scripting.md)).

## Capture from an audio file

`AUDIO_FILE` is the path to a recording in any format your speech-to-text server accepts:

```bash
taskvoice record --file AUDIO_FILE
```

- The whole file is sent in one request, so very long compressed files depend on the server's limits ([Known limitations](troubleshooting.md#known-limitations)).
- The file is not copied. If transcription fails, run the command again with the same file.
- Re-recording (<kbd>r</kbd>) is not available in Review.

## Steer a single capture

`-i` (`--instructions`) adds instructions to the LLM pass for this run only:

```bash
taskvoice record -i "only deadlines"
```

It is added after your standing instructions from the config file and the repository. [Custom instructions](configuration.md#custom-instructions) explains how they combine and lists every command that accepts `-i`.

## The Review screen

Review shows the transcript at the top, one card per proposed item, and the keys at the bottom. Each card's label says what the item does:

| Label | Item |
| --- | --- |
| `+ TODO` | New task |
| `◆ FINDING` | New finding |
| `✓ DONE` | Complete an existing task |
| `✎ EDIT` | Update an existing task |
| `✎ NOTE` | Annotate an existing task |
| `▶ START`, `■ STOP` | Start or stop an existing task |

- A change to an existing task shows the target task's working ID (such as `#3`) and description, with any closing note, annotation or rename on a line beneath it. If the task is not in the current open-task snapshot, it falls back to a short UUID prefix such as `[920e1486]`.
- Below the description, small labels show the project, due date, wait date, priority and tags.
- A skipped item shows `⊘ SKIP`.
- Press <kbd>d</kbd> to see the exact `task` commands.

### Commit or skip items

1. Optional: select an item with <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd>.
2. Optional: press <kbd>x</kbd> or <kbd>Space</kbd> to skip the selected item; press it again to bring it back. Selecting and skipping work when there is more than one item.
3. Press <kbd>Enter</kbd> to commit every item that is not skipped. If you skipped all of them, Review asks you to unskip one or discard instead.

### Change an item

| Key | Effect | Works on |
| --- | --- | --- |
| <kbd>t</kbd> | Switch between task and finding | New tasks and findings |
| <kbd>g</kbd> | Switch between global (no project) and the current project | New tasks and findings |
| <kbd>p</kbd> | Cycle the priority: H, M, L, none | New tasks and updates |
| <kbd>d</kbd> | Show or hide the `task` commands that will run | Every item |

For a change to an existing task, <kbd>t</kbd> reminds you to use the editor instead.

### Edit everything in your editor

1. Press <kbd>e</kbd>. taskvoice opens `$VISUAL`, else `$EDITOR`, else `vi`, with a TOML draft (JSON is also accepted) that holds every item and, if there is one, the transcript.
2. Change any field or kind, delete items, or add new ones. With [transcript annotations](#transcript-annotations) on, the `transcript` you save is what gets attached; clear it to attach none.
3. Save and close the editor. Review shows the edited items.

The model can change only tasks included in the prompt it received. The same restriction applies to a repaired reply. In the editor you can target any open task in the current Review snapshot. Taskvoice resolves a working ID to its UUID before confirmation, so renumbering cannot redirect the action. It checks the task status and project again before writing.

If the draft has an invalid target or another error, Review shows the problem and keeps the draft file so your edits are not lost.

### Re-record

Press <kbd>r</kbd> to throw the recording away and record again. This works only for microphone captures, not for `--file`, `retry` or meetings.

### Similar-task hints

A line such as `↳ similar to open #12: "Fix the tokenizer test"` means a new task or finding shares several words with an open task or a recent finding in the project. taskvoice computes this on your machine, without a server request. If the item is a duplicate in a multi-item batch, skip it with <kbd>x</kbd> (with a single item, discard the capture or edit it with <kbd>e</kbd>).

### When the LLM cannot structure a capture

Sometimes the LLM cannot turn a capture into items:

- the request fails, for example because the server is down or rejects your API key, or
- its reply is still unusable after one repair request, for example not valid JSON, an invalid date, or a target omitted from the prompt.

Review then shows the whole transcript as a single task with a warning (and with `--yes --json`, the warning is included in the JSON `warnings` list). Commit it as it is, fix it with <kbd>e</kbd>, or discard it. Nothing is saved for `retry` in this case. The item counts as unreviewed, so it gets your `behavior.inbox_tag` (if you set one) even when you confirm it. To fix the cause, see [Connect your servers](connect-servers.md) and [Troubleshooting](troubleshooting.md).

### Discard

<kbd>Esc</kbd> or <kbd>q</kbd> asks for a second press before it discards the capture; <kbd>Ctrl</kbd>+<kbd>C</kbd> discards at once. See [Discarding](keys.md#discarding).

## Captures without review

These captures count as unreviewed:

- **Global hotkey** (`taskvoice toggle`): committed without a Review screen. The second press stops the recording, and a notification lists what was saved. See [Global hotkey](integrations.md#global-hotkey).
- **`--yes`** on `taskvoice`, `record`, `text`, `retry` or `meeting`: everything the LLM proposes is committed without a Review screen. Scripts and pipes need it ([Scripting](scripting.md)).
- **LLM fallback output** ([above](#when-the-llm-cannot-structure-a-capture)), even when you confirm it in Review.

To find them later, set an inbox tag in your config file (unset by default):

```toml
[behavior]
inbox_tag = "inbox"
```

New tasks and findings from unreviewed captures then carry `+inbox`. The tag is never added by `add`, `note` or coding-agent (MCP) tools, or to changes to existing tasks. List the tagged tasks with:

```bash
task +inbox list
```

Unreviewed captures can be reverted with `taskvoice undo` like any other ([Undo changes and recover failed captures](undo-and-retry.md)).

## Transcript annotations

With `behavior.annotate_transcript` on (the default), each new task and finding from a capture gets a `transcript: …` annotation holding the raw transcript, when it differs from the description.

- It is skipped when one capture creates tasks in more than one project, so speech about one project does not end up in another.
- You can edit or clear it in the <kbd>e</kbd> draft before committing.
- Set `annotate_transcript = false` under `[behavior]` to turn it off ([Configuration](configuration.md)).

Next: [Keyboard reference](keys.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Daily commands](daily-use.md)
