# Capture and review

Once your [servers are connected](connect-servers.md), turn speech, text or an audio file into changes you can check before saving.

[Speak](#capture-from-the-microphone) · [Type](#capture-typed-or-piped-text) · [Use a file](#capture-from-an-audio-file) · [Review](#the-review-screen) · [Auto-save](#captures-without-review)

## How a capture works

In a repository called `paper`, imagine you say “Send the draft tomorrow. The editor needs a PDF. I finished the figures.”

![taskvoice record --file memo.wav transcribes a voice memo and proposes three changes for the paper project: a new task, Send draft, due tomorrow; a finding, Editor needs a PDF; and marking task 5, Prepare figures, as done. Tab opens the new task's fields and its due date is changed to three days from now. Enter saves all three, the receipt lists them, and task list shows Send draft in Taskwarrior.](assets/hero.gif)

Here the model matched “the figures” to an existing task. Check the match before you save. The editor’s request becomes a **finding**, a note you can [search later](daily-use.md#search-findings).

1. For audio, taskvoice sends the recording to your speech-to-text server. Typed input skips this step.
2. The language model receives the text and a selection of open tasks. [Check what goes to each server](privacy.md#what-leaves-your-machine).
3. In an interactive terminal, [Review](#the-review-screen) lets you check the project and change or skip items. Press <kbd>Enter</kbd> to save. The [hotkey and `--yes`](#captures-without-review) bypass this step.
4. taskvoice runs `task` and prints a receipt. In this example, the draft's due date was changed to three days from now in Review before saving.

```text
✓ #6  Send draft  proj:paper  due:Fri Dec 25 · in 3d
◆ logged (+finding)  Editor needs a PDF  proj:paper
✓ done #5  Prepare figures
  undo: taskvoice undo · 1.7s
```

If Taskwarrior rejects an item partway through, the receipt still lists every item that was saved. The error below it gives Taskwarrior's reason and says where the rest was kept, so `taskvoice retry` saves only those ([What retry picks up](undo-and-retry.md#what-retry-picks-up)).

### What a capture can propose

A capture can create tasks and findings, complete a task with an optional closing note, add an annotation, start or stop work, or change a description, project, date, priority or tags. “Wait until next week” can become an update to a task’s wait date.

A capture cannot delete tasks. Deletion requires confirmation in [Today or Triage](daily-use.md#plan-your-day).

## Capture from the microphone

1. Open a terminal in your [project](projects.md#how-the-project-is-chosen).
2. Start recording. The microphone opens immediately and you’ll see a live waveform. Bars turn red only when the input comes close to clipping; move away from the microphone or lower its input level then. A problem with the microphone shows on its own line below.

   ```bash
   taskvoice
   ```

3. Say what you want to remember.
4. Optional: press <kbd>Space</kbd> to pause, and again to resume.
5. Press <kbd>Enter</kbd> to stop. taskvoice transcribes and structures the recording.
6. Check the items on the Review screen and press <kbd>Enter</kbd> to commit them.

- If the recording is silent or too short, taskvoice prints "Nothing heard" and saves nothing. See [Troubleshooting](troubleshooting.md).
- A recording stops on its own after `audio.max_duration_secs` seconds (default 600, or set `0` for no limit) and goes on to Review with a warning. Hotkey captures that hit the limit are committed directly.
- If the state directory is writable, taskvoice saves the audio there before sending it. This can help you recover a failed capture. See [When something fails](undo-and-retry.md#when-something-fails).

### Stop after silence

Set `audio.stop_after_silence_secs` (for example `3`) to end a recording by itself once you have spoken and then stayed quiet that long; `taskvoice config set audio.stop_after_silence_secs 3` does it. It is off by default, and values below 2 seconds are raised to 2.

- It starts counting only after it heard speech, so thinking before you speak never ends a recording.
- Quiet means close to your room's own background level, so a soft voice keeps the recording going. In a room about as loud as your voice it never stops by itself.
- For the last seconds the key hints are replaced by a countdown such as `Stopping in 2s`; speaking again, or pausing with <kbd>Space</kbd>, starts the count over.
- It applies to `taskvoice`, `record` and the hotkey (which then stops without a second press). Spoken `ask` questions and meetings ignore it.

## Capture typed or piped text

Use this in a terminal to skip transcription and open Review.

```bash
taskvoice text "Send the draft tomorrow. The editor needs a PDF."
```

Typing the words without `text` (`taskvoice "Send the draft tomorrow"`) asks first whether to capture them as text; Enter agrees. It works without the quotes too, and then the question names a command the first word resembles. A mistyped command (`taskvoice tody`) only gets the suggestion of the command you meant, and nothing is sent. Without a terminal to ask on, the words are an error that names the `taskvoice text` command to run (exit code 2).

> **Piped input saves automatically.** With no text arguments, `taskvoice text` reads from standard input. A pipe requires `--yes`, which lets the model’s proposals change Taskwarrior without your review. See [running without a terminal](scripting.md#running-without-a-terminal).

## Capture from an audio file

Replace `AUDIO_FILE` with the path to a recording in a format your speech-to-text server accepts.

```bash
taskvoice record --file AUDIO_FILE
```

- The whole file is sent in one request, so very long compressed files depend on the server's limits ([Known limitations](troubleshooting.md#known-limitations)).
- A WAV file in another format, such as 48 kHz stereo, is sent as 16 kHz mono, the format speech-to-text works in, which makes the upload several times smaller. Other formats, and WAV files taskvoice cannot read, are sent as they are. A WAV file longer than two hours (by its header) is refused rather than converted or sent; use `taskvoice meeting --file`, which transcribes it in chunks.
- The file is not copied. If transcription fails, run the command again with the same file.
- Re-recording (<kbd>r</kbd>) is not available in Review.

## Steer a single capture

Use `-i` (`--instructions`) to guide the language model for this run only.

```bash
taskvoice record -i "only deadlines"
```

It is added after your standing instructions from the config file and the repository. [Custom instructions](configuration.md#custom-instructions) explains how they combine and lists every command that accepts `-i`.

Descriptions stay in the language you spoke or typed. To write a repository's tasks in one language whatever you speak, set [`language`](projects.md#per-repository-settings) in its `.taskvoice.toml`, or ask for it in your instructions.

### Attach the clipboard

Add `--clipboard` to attach what you copied, such as a link or an error message, to the new tasks of this capture.

```bash
taskvoice text --clipboard "Reply to the reviewers"
```

- taskvoice reads the clipboard once, when the capture starts. It removes line breaks and control characters and keeps at most 2000 characters.
- Review shows the text under the transcript, and the line above the keys says whether it is attached. When you save, each new task and finding gets it as a `clipboard: …` annotation. Changes to existing tasks do not.
- When the capture is saved for `taskvoice retry` (the model is down, or you press `s`), the clipboard text is saved with it. `retry` shows it in Review again and attaches it. `retry --yes` skips Review, so it leaves such a capture queued and exits with code 1.
- The capture never sends the clipboard to the speech or language model. Once saved, it is an annotation like any other, so a later `taskvoice ask` can include it with the task. See [Privacy](privacy.md#what-leaves-your-machine).
- It works with bare `taskvoice`, `record` and `text`. `--yes` refuses it, because Review must show the text first; `--dry-run` [shows the annotation](scripting.md#preview-a-capture) instead.
- On macOS taskvoice runs `pbpaste`. On Linux it runs `wl-paste` under Wayland, otherwise `xclip` or `xsel`. To use another program, set `TASKVOICE_CLIPBOARD_COMMAND` to its path; taskvoice runs it without arguments and reads what it prints. If nothing can be read, or the clipboard holds no text, the capture stops before recording.

## The Review screen

Review shows the transcript at the top, one card per proposed item, and the keys at the bottom. Read each card’s label to see what will change.

![Review of the typed capture Send the draft tomorrow, buy a birthday present, with two new tasks for the paper project. Tab opens the first task's fields and to the editor is added to its title; after Enter the card shows the new title with was Send draft beneath it. u undoes that change and the line above the items says Undid the last change. Space skips the second task, which then shows SKIP, and Enter saves the first: the receipt shows task 5, Send draft, due tomorrow.](assets/review.gif)

In this recording, <kbd>Tab</kbd> changes a title, <kbd>u</kbd> takes the change back, <kbd>Space</kbd> skips the second item and <kbd>Enter</kbd> saves the rest.

| Label | Item |
| --- | --- |
| `+ TODO` | New task |
| `◆ FINDING` | New finding |
| `✓ DONE` | Complete an existing task |
| `✎ EDIT` | Update an existing task |
| `✎ NOTE` | Annotate an existing task |
| `▶ START`, `■ STOP` | Start or stop an existing task |

- A change to an existing task shows the target task's working ID (such as `#3`) and description, with any closing note, annotation or rename on a line beneath it. If the task is not in the current open-task snapshot, it falls back to a short UUID prefix such as `[920e1486]`.
- Check the project, due date, wait date, priority and tags below the description. A finding always gets the finding tag, so its card does not repeat it. An item can name a different project from [the default](projects.md#how-the-project-is-chosen), even when you use `-p`.
- Dates name the day they resolve to, such as `due:Tue Dec 08 · tomorrow`. “Tomorrow” is counted from when you spoke, even when you [retry](undo-and-retry.md#what-retry-picks-up) days later.
- A skipped item shows `⊘ SKIP`.
- A field you changed in Review shows `old → new`, such as `due:Mon Dec 28 → Wed Dec 23 · tomorrow`, and a new title shows the old one beneath it.
- The line above the keys says what <kbd>Enter</kbd> saves, such as `Saves 2 of 3 items.`, and whether the [transcript](#transcript-annotations) goes with the new tasks.
- Press <kbd>c</kbd> to see the change as `task` commands, and <kbd>?</kbd> for every key.

### Commit or skip items

1. Optional: select an item with <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd>.
2. Optional: press <kbd>Space</kbd> (or <kbd>x</kbd>) to skip the selected item. Press it again to bring it back. Selecting and skipping work when there is more than one item. After a skip the whole transcript is no longer attached to the other tasks, since it may mention the skipped one; the line above the keys says so.
3. Press <kbd>Enter</kbd> to save **all unskipped items**, including any below the visible area. If you skipped all of them, Review asks you to unskip one or discard instead.

### Change an item

Press <kbd>Tab</kbd> to open the selected item's fields beneath its title, change them, and press <kbd>Enter</kbd> to save the item (<kbd>Esc</kbd> leaves it as it was). Only the fields the item's kind uses are offered: the title or note, due and wait dates, priority, project and tags. Dates take the forms `taskvoice add --due` takes, such as `tomorrow`, `friday`, `+3d` or `2026-12-24`; a date that does not fit keeps the field open with the reason. See [Changing an item in place](keys.md#changing-an-item-in-place) for the keys.

| Key | Effect | Works on |
| --- | --- | --- |
| <kbd>Tab</kbd> | Change the fields in place | Every item except start and stop |
| <kbd>t</kbd> | Switch between task and finding | New tasks and findings |
| <kbd>g</kbd> | Switch between global (no project) and the current project | New tasks and findings |
| <kbd>p</kbd> | Cycle through high, medium, low and no priority | New tasks and updates |
| <kbd>u</kbd> | Undo the last change made in Review | Every item |

A key that does not apply to the selected item, such as <kbd>p</kbd> on a finding, says why in the line above the items.

If a change corrected a misheard name or term, for example “Laura” to “LoRA”, Review offers to [remember the spelling](#remember-corrected-spellings): press <kbd>m</kbd>. Nothing is remembered unless you press it.

### Edit everything in your editor

1. Press <kbd>e</kbd>. taskvoice opens `$VISUAL`, else `$EDITOR`, else `vi`, with a TOML draft (JSON is also accepted) that holds every item and, if there is one, the transcript.
2. Change any field or kind, delete items, or add new ones. To omit the [transcript annotation](#transcript-annotations), clear the `transcript` field.
3. Save and close the editor. Review shows the edited items; <kbd>u</kbd> brings back the items as they were before.

Each item starts with a comment that numbers and names it like its card. A change to an existing task names it by its number, with its title beside it, and completing a task is `kind = "done"`. A skipped item carries `skip = true`: delete that line to bring it back, or add it to skip another. Items you did not change come back with their skips and the changes you made in Review.

```toml
# 1. DONE #5 Prepare figures
[[items]]
kind = "done"
description = "sent to the editor"
target = "#5"  # Prepare figures
tags = []

# 2. TODO Buy a present (skipped)
[[items]]
kind = "todo"
description = "Buy a present"
tags = []
skip = true
```

Here too, if your edit corrected a misheard name or term, press <kbd>m</kbd> to remember its spelling.

The model can change only tasks included in the prompt it received. The same restriction applies to a repaired reply. In the editor you can target any open task in the current Review snapshot. taskvoice resolves a working ID to its UUID before confirmation, so renumbering cannot redirect the action. It checks the task status and project again before writing.

If the draft has a mistake, such as a missing quote or an invalid target, Review says what is wrong, for syntax with the line and column, and keeps your draft. Press <kbd>e</kbd> again to open that draft and correct it. If you changed cards in between, the corrected draft replaces those changes; <kbd>u</kbd> brings them back. To give a draft up and start again from the cards, save it empty.

### Re-record

Press <kbd>r</kbd> to throw the recording away and record again. This works only for a fresh microphone capture.

### Similar-task hints

A line such as `↳ similar to open #12: "Fix the tokenizer test"` means a new task or finding shares several words with an open task or a recent finding in the project. taskvoice computes this on your machine, without a server request. If the item is a duplicate in a multi-item batch, skip it with <kbd>Space</kbd> (with a single item, discard the capture or edit it with <kbd>e</kbd>).

When the match is an open task, <kbd>a</kbd> keeps the new details without a duplicate. Each press moves to the next choice, and the card shows the result before you save:

| Press | The card becomes | On commit |
| --- | --- | --- |
| once, `[a] add to #12` | `✎ NOTE` on #12 | The new item's text is added to #12 as a note |
| twice, `[a] update #12 instead` | `✎ EDIT` of #12 | #12 takes the new item's title, dates, priority and tags; its project stays |
| three times, `[a] keep separate` | The new item again | A new task, as proposed |

The result is an ordinary change to #12, so the receipt and [`taskvoice undo`](undo-and-retry.md#preview-and-undo) treat it like any other.

### When the LLM cannot structure a capture

The LLM may be unreachable, reject your API key or time out. Its reply may also stay unusable after one repair request. Then taskvoice shows your words and asks what to do with them:

```text
⚠ LLM unreachable (127.0.0.1:8080): your words are not structured
Enter review as one task · s save for later · Esc discard
```

- <kbd>s</kbd> keeps the words for `taskvoice retry` (stage `llm`), says so and exits with code 1, because nothing was written to Taskwarrior. Retry starts again at structuring once the model answers, without recording or transcribing again. Closing the terminal at this question does the same.
- <kbd>Esc</kbd> discards them.
- <kbd>Enter</kbd> opens Review with the **entire transcript as one task**, with one line saying why and one beneath it naming what usually fixes it:

  ```text
  ⚠ LLM unreachable (127.0.0.1:8080): kept your words as one task · [e] edit
      ↳ taskvoice doctor checks the LLM server and says what to change
  ```

  For an unusable reply the line beneath names `llm.response_format = "json_schema"` and `llm.disable_thinking = true` (those not yet set); for a timeout, thinking off or a longer `llm.timeout_secs`. Press <kbd>e</kbd> to fix the draft, keep it as it is or discard it. No copy waits in `retry` once you discard it here.

With `--plain` the question is a line: an empty answer reviews, `d` discards, `s` (or anything else) saves for later. The item counts as unreviewed for the [inbox tag](#captures-without-review), even if you confirm it. Its receipt says `saved word for word`. See [Troubleshooting](troubleshooting.md#every-capture-becomes-one-task-with-your-raw-words).

Nobody reviews a capture made with `--yes` or the [global hotkey](integrations.md#global-hotkey), so taskvoice writes nothing to Taskwarrior then. It keeps your words for `taskvoice retry` (stage `llm`) and exits with code 1. The error names the saved file, and the hotkey sends a notification. An unusable reply is handled the same way: an unattended capture writes only items that the LLM structured or that a person confirmed. Add `--allow-fallback` to save the words as one task anyway, as earlier versions did.

### Discard

Press <kbd>Esc</kbd> or <kbd>q</kbd>, then <kbd>y</kbd> at the [discard question](keys.md#discarding). <kbd>Ctrl</kbd>+<kbd>C</kbd> discards immediately in Review.

## Captures without review

The following captures count as unreviewed.

- The **global hotkey** (`taskvoice toggle`) skips Review. The second press stops the recording, and a notification lists what was saved. See [Global hotkey](integrations.md#global-hotkey).
- **`--yes`** applies proposals without Review when capturing, [retrying](undo-and-retry.md#retry-a-saved-capture) or processing a meeting. See [Scripting](scripting.md). To see first what it would apply, run the same `text`, `record --file` or `retry` command with `--dry-run`, which [prints the proposals](scripting.md#preview-a-capture) and writes nothing.
- The [single-task fallback](#when-the-llm-cannot-structure-a-capture) counts even when you confirm it in Review, and with `--allow-fallback`.

To find them later, set an inbox tag in your config file (unset by default).

```toml
[behavior]
inbox_tag = "inbox"
```

New tasks and findings from unreviewed captures then carry `+inbox`. The tag is never added by `add`, `note` or coding-agent (MCP) tools, or to changes to existing tasks. To list the open tasks with this tag, run the following command.

```bash
task +inbox list
```

[Preview undo](undo-and-retry.md#preview-and-undo) before reversing an automatic write.

## Review captures later: the inbox

The inbox holds captures that nothing has written to Taskwarrior yet, until you review them. Three things put captures there:

- **The [global hotkey](integrations.md#global-hotkey) in inbox mode.** Set `behavior.hotkey_inbox = true` in your config file, or run `taskvoice toggle --inbox` for one capture (`--no-inbox` overrides the setting the other way). The hotkey still records, transcribes and asks the model, then queues the proposals, a spoken "done" included, and a notification says how many wait. If the model is unavailable, the words wait unstructured, and opening them asks the model then.
- **[`taskvoice import DIR`](integrations.md#import-recordings-from-a-synced-folder)** queues recordings from a folder, such as your phone's synced voice memos: transcribed, not structured yet.
- **[`taskvoice harvest`](coding-agents.md#keep-what-a-session-found)**, when enabled with `agents.harvest_sessions = true`, queues findings and follow-up tasks proposed from the end of a coding-agent session.

List what waits, oldest first, with when it was said, the project, where it came from and the start of the words:

```bash
taskvoice inbox --list
```

```text
◆ Inbox: 2 captures wait for review
  20261222-091500-000-0ddd92  09:15 · proj:paper · hotkey · 1 proposal
      the ablation run is done
  20261222-093000-000-4b1a07  09:30 · proj:paper · hotkey · not structured yet
      email the reviewers about the camera-ready deadline
  `taskvoice inbox` opens the oldest, `taskvoice inbox NAME` a given one
```

![taskvoice import -p paper voice-memos transcribes two recordings and queues them in the inbox. taskvoice inbox --list then shows two captures waiting for review in the paper project, imported from voice-memo-1.wav and voice-memo-2.wav and not structured yet, with their words: Ask Ben for the camera-ready template, and The ablation run is done. Rank 16 matched full fine-tuning.](assets/inbox.png)

Here `taskvoice import -p paper` queued two phone recordings for the `paper` project. Their words are transcribed but not structured yet.

`taskvoice inbox` opens the oldest capture in [Review](#the-review-screen), in the project and directory it was made in. The rest keep waiting.

- Relative dates such as "tomorrow" count from when you spoke.
- If a task a proposal acts on was edited, completed or deleted since you spoke, a warning above the proposals names it by number.
- Confirming writes the capture and removes it from the inbox. Leaving Review with <kbd>Esc</kbd> and <kbd>y</kbd>, or closing the terminal, keeps it there.
- `taskvoice inbox NAME --drop` discards one (without a name it asks first).

The inbox opens only in Review: it needs a terminal and refuses `--yes`. Only one inbox or `retry` opens a capture at a time; a second one waits. `taskvoice status` counts the captures waiting. The inbox is not the [inbox tag](#captures-without-review), which marks tasks that reached Taskwarrior without Review.

## Remember corrected spellings

When speech-to-text keeps writing a name or term wrongly, remember how it is spelled. Captures in the project then send it with your [vocabulary](connect-servers.md#language-and-vocabulary) to the speech-to-text server and the LLM.

```bash
taskvoice spellings add LoRA --heard Laura     # for this repository's project
taskvoice spellings add PyTorch --global       # for every project
taskvoice spellings                            # list them; ✓ marks those used here
taskvoice spellings remove LoRA                # forget the one for this project
```

- A spelling for a project also applies to its subprojects: one for `paper` is used in `paper.ablation`, but not in another project, so “Call Laura” elsewhere stays as it is. Without a project (outside a repository, or with `--global`) it applies everywhere. `-p` names another project.
- `--heard` is kept for the list only and never sent.
- taskvoice keeps up to 200 spellings in `spellings.json` in the [state directory](privacy.md#what-is-stored-on-your-machine), readable only by you, and sends at most the 50 newest that apply to a capture.
- If that file is damaged or a newer taskvoice wrote it, captures go on without its words and say so, and `taskvoice spellings` leaves the file as it is.
- Set `behavior.remember_spellings = false` to stop sending them without deleting them. `taskvoice spellings --json` lists them for scripts.

## Transcript annotations

By default, taskvoice can attach your words as a `transcript: …` annotation to new tasks and findings. It omits empty text and text that repeats the description.

- If you skip an item in Review, taskvoice leaves the **unedited transcript** off the remaining items. This keeps skipped content out of their annotations.
- A batch spanning multiple projects suppresses the transcript to avoid sharing text between projects.
- Press <kbd>e</kbd> to edit or clear the transcript before saving. Deliberately edited text can still be attached when you skip an item. Clear the field to omit it.
- To disable transcript annotations by default, set `annotate_transcript = false` under `[behavior]` in [your config](configuration.md).
- [`--clipboard`](#attach-the-clipboard) adds a `clipboard: …` annotation next to it. A skip does not remove it, because you chose it for the capture.

Next: [Keyboard reference](keys.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Daily commands](daily-use.md)
