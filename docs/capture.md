# Capture and review

Once your [servers are connected](connect-servers.md), turn speech, text or an audio file into changes you can check before saving.

[Speak](#capture-from-the-microphone) · [Type](#capture-typed-or-piped-text) · [Use a file](#capture-from-an-audio-file) · [Review](#the-review-screen) · [Without review](#captures-without-review) · [Inbox](#review-captures-later-the-inbox)

## How a capture works

In a repository called `paper`, imagine you say “Send the draft tomorrow. The editor needs a PDF. I finished the figures.”

![taskvoice record --file memo.wav transcribes a voice memo and proposes three changes for the paper project: a new task, Send draft, due tomorrow; a finding, Editor needs a PDF; and marking task 5, Prepare figures, as done. Tab opens the new task's fields and its due date is changed to three days from now. Enter saves all three, the receipt lists them, and task list shows Send draft in Taskwarrior.](assets/hero.gif)

Here the model matched “the figures” to an existing task. Check the match before you save. The editor’s request becomes a **finding**, a note you can [search later](daily-use.md#search-findings).

1. For audio, taskvoice sends the recording to your speech server. Typed input skips this step.
2. The language model receives the text and a selection of open tasks, and sorts the text into tasks and findings. [Check what goes to each server](privacy.md#what-leaves-your-machine).
3. In an interactive terminal, [Review](#the-review-screen) lets you check the project and change or skip items. Press <kbd>Enter</kbd> to save. The [hotkey and `--yes`](#captures-without-review) skip this step.
4. taskvoice runs `task` and prints a receipt. In this example, the draft's due date was changed to three days from now in Review before saving.

```text
✓ #6  Send draft  proj:paper  due:Sat Dec 26 · in 3d
◆ logged (+finding)  Editor needs a PDF  proj:paper
✓ done #5  Prepare figures
  undo: taskvoice undo
```

If Taskwarrior refuses an item partway through, the receipt still lists what was saved. The error below it says why, and the rest waits in the [inbox](#review-captures-later-the-inbox).

### What a capture can propose

A capture can create tasks and findings, mark a task done with an optional closing note, add a note, start or stop work, or change a title, project, date, priority or tags. “Wait until next week” can change a task’s wait date.

A capture cannot delete tasks. Delete them in [Today or Triage](daily-use.md#plan-your-day), which ask first.

## Capture from the microphone

1. Open a terminal in your [project](projects.md#how-the-project-is-chosen).
2. Start recording. The microphone opens at once and bars show how loud you are. Red bars mean the input is too loud: move away from the microphone or lower its input level.

   ```bash
   taskvoice
   ```

3. Say what you want to remember.
4. Optional: press <kbd>Space</kbd> to pause, and again to resume.
5. Press <kbd>Enter</kbd> to finish. taskvoice transcribes the recording and sorts it into tasks.
6. Check the items on the [Review screen](#the-review-screen) and press <kbd>Enter</kbd> to save them.

- If the recording is silent or too short, taskvoice prints "Nothing heard" and saves nothing. See [Troubleshooting](troubleshooting.md).
- A recording stops on its own after `audio.max_duration_secs` seconds (default 600, or set `0` for no limit) and goes on to Review with a warning.
- taskvoice keeps a copy of the recording until you save or discard the capture, so a failure or a closed window does not lose it. See [When something fails](undo-and-retry.md#when-something-fails).

### Stop after silence

Set `audio.stop_after_silence_secs` (for example `3`) to end a recording by itself once you have spoken and then stayed quiet that long; `taskvoice config set audio.stop_after_silence_secs 3` does it. It is off by default, and values below 2 seconds are raised to 2.

- It starts counting only after it heard speech, so thinking before you speak never ends a recording.
- Quiet means close to your room's own background level, so a soft voice keeps the recording going. In a room about as loud as your voice it never stops by itself.
- For the last seconds a countdown such as `Stopping in 2s` replaces the key bar. Speaking again, or pausing with <kbd>Space</kbd>, starts the count over.
- It applies to `taskvoice`, `record` and the hotkey (which then stops without a second press). Spoken `ask` questions and meetings ignore it.

## Capture typed or piped text

Use this in a terminal to skip transcription and open Review.

```bash
taskvoice text "Send the draft tomorrow. The editor needs a PDF."
```

If you leave out `text` (`taskvoice "Send the draft tomorrow"`), taskvoice asks first whether to turn the words into tasks. A mistyped command such as `taskvoice tody` only gets the command you probably meant, and nothing is sent.

> **Piped input needs `--yes`, which saves without Review.** With no text arguments, `taskvoice text` reads from standard input. Without `--yes` (or `--dry-run`), it refuses before contacting a server; with `--yes`, the model’s proposals change Taskwarrior without your review. See [running without a terminal](scripting.md#running-without-a-terminal).

## Capture from an audio file

Replace `AUDIO_FILE` with the path to a recording in a format your speech server accepts.

```bash
taskvoice record --file AUDIO_FILE
```

- The whole file is sent in one request, so very long compressed files depend on the server's limits ([Known limitations](troubleshooting.md#known-limitations)).
- A WAV file in another format, such as 48 kHz stereo, is sent as 16 kHz mono, which makes the upload several times smaller. Other formats, and WAV files taskvoice cannot read, are sent as they are. A WAV file longer than two hours (by its header) is refused rather than converted or sent; use `taskvoice meeting --file`, which transcribes it in parts.
- The file is not copied. If transcription fails, run the command again with the same file.

## Steer a single capture

Use `-i` (`--instructions`) to guide the language model for this run only.

```bash
taskvoice record -i "only deadlines"
```

It is added after your standing instructions from the config file and the repository. [Custom instructions](configuration.md#custom-instructions) explains how they combine and lists every command that accepts `-i`.

Titles stay in the language you spoke or typed. To write a repository's tasks in one language whatever you speak, set [`language`](projects.md#per-repository-settings) in its `.taskvoice.toml`, or ask for it in your instructions.

### Attach the clipboard

Add `--clipboard` to attach what you copied, such as a link or an error message, to the new tasks of this capture.

```bash
taskvoice text --clipboard "Reply to the reviewers"
```

- taskvoice reads the clipboard once, when the capture starts. It removes line breaks and control characters and keeps at most 2000 characters.
- Review shows the text under the transcript, and the line above the keys says whether it is attached. When you save, each new task and finding gets it as a `clipboard: …` note. Changes to existing tasks do not.
- When the capture has to wait in the [inbox](#review-captures-later-the-inbox), the clipboard text waits with it. Review shows it again when you open the capture, so `--yes` refuses such a capture.
- The capture never sends the clipboard to a server. Once saved, it is a note like any other, so a later `taskvoice ask` can include it with the task. See [Privacy](privacy.md#what-leaves-your-machine).
- It works with bare `taskvoice`, `record` and `text`. `--yes` refuses it, because Review must show the text first; `--dry-run` [shows the note](scripting.md#preview-a-capture) instead.
- On macOS taskvoice runs `pbpaste`. On Linux it runs `wl-paste` under Wayland, otherwise `xclip` or `xsel`. To use another program, set `TASKVOICE_CLIPBOARD_COMMAND` to its path; taskvoice runs it without arguments and reads what it prints. If nothing can be read, or the clipboard holds no text, the capture stops before recording.

## The Review screen

Review shows your words at the top, one card per proposed item, and the keys at the bottom. Read each card’s label to see what will change.

![Review of the typed capture Send the draft tomorrow, buy a birthday present, with two new tasks for the paper project. Tab opens the first task's fields and to the editor is added to its title; after Enter the card shows the new title with was Send draft beneath it. u undoes that change and the line above the items says Undid the last change. Space skips the second task, which then shows SKIP, and Enter saves the first: the receipt shows task 5, Send draft, due tomorrow.](assets/review.gif)

In this recording, <kbd>Tab</kbd> changes a title, <kbd>u</kbd> takes the change back, <kbd>Space</kbd> skips the second item and <kbd>Enter</kbd> saves the rest.

| Label | Item |
| --- | --- |
| `+ TASK` | New task |
| `◆ FINDING` | New finding |
| `✓ DONE` | Mark a task done |
| `✎ EDIT` | Change a task |
| `✎ NOTE` | Add a note to a task |
| `▶ START`, `■ STOP` | Start or stop a task |
| `⊘ SKIP` | An item you skipped: it will not be saved |

- An item for an existing task shows that task's number and title. Check that it is the task you meant.
- The header names the [project](projects.md#how-the-project-is-chosen). A card names a project only when its item goes to another one.
- Dates name the day they mean, such as `due:Thu Dec 24 · tomorrow`. “Tomorrow” counts from when you spoke, even if you open the capture days later.
- A change shows the old and the new value, such as `due:Thu Dec 24 → Sat Dec 26 · in 3d`, whether the model proposed it or you made it in Review. A new title shows the old one beneath it.
- What the model proposed but taskvoice cannot use is listed as `⊘ Left out`, with the reason. The other items stay usable.
- When not every item fits, a line such as `↓ 4 more below · Enter saves all 9` says so. <kbd>↓</kbd> shows the rest.
- A long transcript shows only its start: press <kbd>v</kbd> for all of it. <kbd>c</kbd> shows the changes as `task` commands, and <kbd>?</kbd> lists every key.

### Save or skip items

1. Optional: select an item with <kbd>↑</kbd>/<kbd>↓</kbd>.
2. Optional: press <kbd>Space</kbd> to skip the selected item, and again to bring it back. You can skip when there is more than one item.
3. Press <kbd>Enter</kbd> to save **every item that is not skipped**, including any below the visible area. The key bar shows how many, such as `[Enter] save 2 of 3`.

### Change an item

Press <kbd>e</kbd> or <kbd>Tab</kbd> to open the selected item's fields beneath its title, change them, and press <kbd>Enter</kbd>. <kbd>Esc</kbd> leaves the item as it was. You can change the title or note, the due and wait dates, the priority, the project and the tags, as far as the item has them. See [Changing an item in place](keys.md#changing-an-item-in-place) for the keys and the dates you can type.

Two changes have a key of their own: <kbd>p</kbd> cycles through high, medium, low and no priority, and <kbd>t</kbd> switches between task and finding. <kbd>u</kbd> undoes the last change made in Review.

If a change corrected a misheard name or term, for example “Laura” to “LoRA”, Review offers to [remember the spelling](#remember-corrected-spellings): press <kbd>m</kbd>.

### Edit everything in your editor

1. Press <kbd>E</kbd>. taskvoice opens `$VISUAL`, else `$EDITOR`, else `vi`, with a TOML draft (JSON is also accepted) that holds every item and, if there is one, the transcript.
2. Change any field or kind, delete items, or add new ones. To leave out the [transcript](#transcript-annotations), clear the `transcript` field.
3. Save and close the editor. Review shows the edited items; <kbd>u</kbd> brings back the items as they were before.

Each item starts with a comment that numbers and names it like its card. An item for an existing task names it by its number in `target`; you can give the number of any open task. A new task is `kind = "todo"`. A skipped item carries `skip = true`: delete that line to bring it back, or add it to skip another. Items you did not change come back with their skips and the changes you made in Review.

```toml
# 1. DONE #5 Prepare figures
[[items]]
kind = "done"
description = "sent to the editor"
target = "#5"  # Prepare figures
tags = []

# 2. TASK Buy a present (skipped)
[[items]]
kind = "todo"
description = "Buy a present"
tags = []
skip = true
```

If the draft has a mistake, such as a missing quote or an unknown task number, Review says what is wrong and keeps your draft. Press <kbd>E</kbd> again to open that draft and correct it. If you changed cards in between, the corrected draft replaces those changes; <kbd>u</kbd> brings them back. To give a draft up and start again from the cards, save it empty.

### Record again

Press <kbd>r</kbd> to throw the recording away and record again. This works only for a microphone capture you have just made.

### Similar-task hints

A line such as `↳ similar to open #12: "Fix the tokenizer test"` means a new task or finding shares several words with an open task or a recent finding in the project. taskvoice finds these on your computer, without asking a server. If the item is a duplicate, skip it with <kbd>Space</kbd>, or discard the capture if it is the only item.

When the match is an open task, <kbd>a</kbd> keeps the new details without a duplicate. Each press moves to the next choice, and the card shows the result before you save:

| Press | The card becomes | When you save |
| --- | --- | --- |
| once, `[a] add to #12` | `✎ NOTE` on #12 | The new item's text is added to #12 as a note |
| twice, `[a] update #12 instead` | `✎ EDIT` of #12 | #12 takes the new item's title, dates, priority and tags; its project stays |
| three times, `[a] keep separate` | The new item again | A new task, as proposed |

The result is an ordinary change to #12, so the receipt and [`taskvoice undo`](undo-and-retry.md#preview-and-undo) treat it like any other.

<a name="when-the-llm-cannot-structure-a-capture"></a>

### When the model cannot sort a capture

The language model may be unreachable, refuse your API key or answer too late, or its reply may be unusable. taskvoice then shows your words, says what happened and what usually fixes it, and asks what to do:

```text
  ⚠ The language model is not reachable (127.0.0.1:8080). Your words are kept.
    ↳ Start the language model on this computer. `taskvoice doctor` shows what
      is missing.

  [r] try again
  [Enter] review as one task
  [s] keep in the inbox
  [Esc] discard
```

- <kbd>r</kbd> asks the model again, for example after you started its server.
- <kbd>Enter</kbd> opens Review with **all your words as one task**, which you can edit, save or discard. Dates in your words are not read, so set one there if you need it. The receipt says `saved word for word`.
- <kbd>s</kbd> keeps the words in the [inbox](#review-captures-later-the-inbox) and exits with code 1, because nothing reached Taskwarrior. Closing the terminal does the same. You need not speak or type them again.
- <kbd>Esc</kbd>, then <kbd>y</kbd>, discards them.

When the model answered but found no task or finding in your words, taskvoice says so and offers only <kbd>Enter</kbd> and <kbd>Esc</kbd>. It also says so when all you asked for was to delete a task.

Nobody is asked with `--yes` or the [hotkey](integrations.md#global-hotkey). taskvoice then writes nothing to Taskwarrior and keeps your words in the inbox; the error or the notification says so. Add `--allow-fallback` to save the words as one task instead.

If this happens often, see [Troubleshooting](troubleshooting.md#every-capture-becomes-one-task-with-your-raw-words).

### Discard

Press <kbd>Esc</kbd> or <kbd>q</kbd>, then <kbd>y</kbd> to confirm. taskvoice says "Nothing was saved." See [Discarding](keys.md#discarding) for the other screens.

## Captures without review

These captures save without showing you Review first:

- The **[global hotkey](integrations.md#global-hotkey)** (`taskvoice toggle`) saves new tasks and findings at once. Changes to existing tasks wait in the [inbox](#review-captures-later-the-inbox).
- **`--yes`** saves everything the model proposes, changes to existing tasks included. To see first what it would save, run the same `text` or `record --file` command with [`--dry-run`](scripting.md#preview-a-capture).

To find what they saved, set a tag in your config file (unset by default).

```toml
[behavior]
inbox_tag = "inbox"
```

New tasks and findings saved without Review then carry `+inbox`, and so do words [saved as one task](#when-the-model-cannot-sort-a-capture). `add`, `note` and coding agents never add the tag. To list the open tasks with it:

```bash
task +inbox list
```

These tasks are in Taskwarrior already. What waits in the inbox below is not. To take a capture back, [preview undo](undo-and-retry.md#preview-and-undo) first.

## Review captures later: the inbox

The inbox holds every capture that is not finished. Nothing in it has reached Taskwarrior. Captures land there from:

- **A failure**, such as a server that is down, a closed terminal, or <kbd>s</kbd> when [the model cannot sort your words](#when-the-model-cannot-sort-a-capture). See [What is kept](undo-and-retry.md#when-something-fails).
- **The [global hotkey](integrations.md#global-hotkey)**, for changes to existing tasks. It can also queue everything.
- **[`taskvoice import DIR`](integrations.md#import-recordings-from-a-synced-folder)**, for recordings in a folder, such as your phone's voice memos.
- **[`taskvoice harvest`](coding-agents.md#keep-what-a-session-found)**, for what a coding-agent session found, when you turn it on.

When captures wait, Today says so as it opens, and so does `taskvoice status`. List them, oldest first:

```bash
taskvoice inbox --list
```

```text
◆ Inbox: 2 captures wait
  1  2026-12-22 10:15 · proj:paper · import voice-memo-1.wav · not sorted into tasks yet
     Send the draft tomorrow. The editor needs a PDF. I finished the figures.
  2  18:52 · proj:paper · the language model could not sort it into tasks
     Email the reviewers by Friday and book the room
  `taskvoice inbox` opens the oldest, `taskvoice inbox 2` number 2. `taskvoice inbox 2 --drop` discards it.
```

![taskvoice import -p paper voice-memos transcribes two recordings into the inbox. taskvoice inbox --list then numbers the two captures that wait in the paper project, imported from voice-memo-1.wav and voice-memo-2.wav and not sorted into tasks yet, with their words: Ask Ben for the camera-ready template, and The ablation run is done. Rank 16 matched full fine-tuning. The last lines say how to open or discard one.](assets/inbox.png)

Here `taskvoice import -p paper` queued two phone recordings for the `paper` project.

`taskvoice inbox` opens the oldest capture and `taskvoice inbox 2` number 2. taskvoice [does what is still missing](undo-and-retry.md#what-opening-a-capture-continues-with), such as sorting the words into tasks, and shows [Review](#the-review-screen).

- Saving removes the capture from the inbox. Leaving Review, or closing the terminal, keeps it there.
- If a task that a proposal changes was edited, completed or deleted since you spoke, a warning above the items names it.
- `taskvoice inbox 2 --drop` discards a capture for good. By number it shows the words and asks first; by file name (`taskvoice inbox NAME --drop`) it discards without asking, for [scripts](scripting.md#waiting-captures).
- Numbers change when the list does. Scripts [use file names instead](scripting.md#waiting-captures).
- `taskvoice inbox NAME --yes` saves a capture that failed without Review, where `NAME` is its file name. Queued captures always open in Review.

## Remember corrected spellings

When transcripts keep getting a name or term wrong, remember how it is spelled. Captures in the project then send it with your [vocabulary](connect-servers.md#language-and-vocabulary) to the speech server and the language model.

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

By default, taskvoice attaches your words to new tasks and findings from captures as a `transcript: …` note (tasks from [meetings](meetings.md#tasks-from-a-meeting) get a `meeting:` note instead, never the transcript). It leaves out empty text and text that only repeats the title.

- If you skip an item in Review, the transcript is not attached to the other items, since it may mention the skipped one. The same holds when the items go to different projects. The line above the keys says so.
- To attach only part of it, press <kbd>E</kbd> and edit the transcript. Text you edited is attached even when you skip an item. Clear the field to attach nothing.
- To turn this off, set `annotate_transcript = false` under `[behavior]` in [your config](configuration.md).

Next: [Keyboard reference](keys.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Daily commands](daily-use.md)
