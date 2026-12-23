# Undo changes and recover failed captures

Take back a change taskvoice saved, or find what became of a capture that was not saved.

| What happened? | First step |
| --- | --- |
| The receipt shows a change I want to reverse | [Preview undo](#preview-and-undo) |
| Undo stops at a task I edited since | [Skip the conflicting changes](#skip-conflicting-changes) |
| A capture failed, or only some items were saved | [Open what waits](#recover-a-failed-capture) |
| I want to know what taskvoice kept | [Look up what failed](#when-something-fails) |
| Taskwarrior or one of its hooks reported an error | [Check what was saved](#if-taskwarrior-reports-an-error) |
| The command stopped or I lost the receipt | [Check Taskwarrior before repeating anything](#if-a-write-might-have-succeeded) |
| A meeting was interrupted | [Check the meeting](meetings.md#when-writing-tasks-fails) |

## Preview and undo

Undo takes back what taskvoice **saved last, in any project**, and does not ask first. The items of one capture or meeting are taken back together. If a receipt says undo is unavailable, undo would take back something older instead.

1. Preview the changes. This changes nothing, and says when a task has changed since.

   ```bash
   taskvoice undo --dry-run
   ```

   In this example a typed capture with three items was saved last.

   ```text
   Preview: undo would revert 3 changes from your typed capture (just now):
     - reopen task: Fix the tokenizer test
     - remove finding: LoRA rank 16 matched full fine-tuning
     - delete task: Submit camera-ready by Friday
   ```

   Each line says what undo would do to one change. A number is the one the task has now; a completed task has none until it is open again. If a change is in another project than the one you are in, the first line names it, as in `1 change in paper`. A change that left its task as it was says "nothing to revert".

2. Only if the preview matches what you want to reverse, apply the undo.

   ```bash
   taskvoice undo
   ```

   A successful receipt starts with `✓ Reverted` and lists the same changes. If anything failed, [check the remaining changes](#if-undo-partly-fails).

3. Optional: to go further back, preview again before each undo.

![taskvoice undo --dry-run previews reverting 3 changes from a typed capture: delete the task Send draft, remove the finding Editor needs a PDF, and reopen the task Prepare figures. taskvoice undo then reports Reverted 3 changes with the same three lines in the past tense, naming the reopened task as #5.](assets/undo.png)

Here a typed capture saved with `--yes` added a task and a finding and completed a task; the preview and the undo name the same three changes.

Each `add`, `note` or `done`, each action in Today or Triage and each write by a coding agent is a step of its own. Undo does not bring back what `meeting delete` or `inbox --drop` removed, and does not undo `install --apply`.

taskvoice keeps a [limited undo history](privacy.md#what-is-stored-on-your-machine). Scripts can read [JSON results](scripting.md#undo-results).

## What undo reverses

| Saved change | How undo reverses it |
| --- | --- |
| New task or finding | Deletes it, if nobody changed it since |
| Task marked done | Reopens it with its earlier start time and removes the closing note |
| Task deleted in Today or Triage | Restores its earlier status and start time |
| Start or stop | Restores the earlier start time, or clears it |
| Note | Removes the note, if Taskwarrior can tell which one it is |
| Waiting | Restores the earlier wait date |
| Changed task | Reverses only the fields and tags that changed, and removes any note it added |

For example, undoing a priority change keeps a title or tag you edited later in Taskwarrior. If you changed that priority again, undo reports a conflict. If you already put the old value back, undo leaves it alone.

### If undo partly fails

Undo reverts what it can. A conflict or an error stops only the earlier changes to that same task. The receipt lists every change, with the reason for each one it did not revert.

In this example a task got another title after the capture created it.

```text
Reverted 2 of 3 changes from your typed capture (just now):
  - delete task: Send draft
    not reverted: undo conflict for task #4: Task has changed since creation. Refusing to delete it
  - removed finding: Editor needs a PDF
  - reopened #5: Fix the tokenizer test
```

What was not reverted stays in the undo history. Check the task in Taskwarrior, then run `taskvoice undo --dry-run` to see what is left. Other programs can edit your tasks while undo runs, so check the receipt too.

If a receipt says that the undo history could not be written, the change may be in Taskwarrior while undo knows nothing of it. Check the tasks and the preview before you go on.

### Skip conflicting changes

Undo always starts with what was saved last, so a change that conflicts blocks everything older. To keep those tasks as they are, drop the conflicting changes from the undo history.

1. Preview what would be reverted and what would be dropped.

   ```bash
   taskvoice undo --dry-run --skip-conflicts
   ```

2. Only if the preview matches what you want, apply it.

   ```bash
   taskvoice undo --skip-conflicts
   ```

taskvoice reverts what it still can, names each dropped change, and leaves those tasks unchanged. **Dropping a change is permanent.** A change that could not be reverted for another reason, for example because Taskwarrior refused, stays in the undo history.

<a name="retry-a-saved-capture"></a>

## Recover a failed capture

A capture that failed waits in [the inbox](capture.md#review-captures-later-the-inbox), together with captures queued for later. That page says how to open or discard one.

1. Fix the cause. `taskvoice doctor` checks your servers and Taskwarrior.
2. List what waits. Read the warnings even if the list is empty.

   ```bash
   taskvoice inbox --list
   ```

3. Open the capture by its number, for example `taskvoice inbox 2`.

<a name="what-retry-picks-up"></a>

### What opening a capture continues with

| Saved | taskvoice continues with |
| --- | --- |
| A recording | Transcribing, sorting into tasks and Review |
| Words | Sorting into tasks and Review |
| Items (the rest of a capture saved in part, or a reviewed capture Taskwarrior refused) | Review, with only the items that were not saved, as you left them |
| A spoken `ask` question | Transcribing and answering the question. It makes no tasks |

- The capture keeps its project (or none), its directory and its `-i` instructions. `-p PROJECT`, `--no-project` and `-i TEXT` replace them for this run. An item with [a project of its own](projects.md#turn-it-off) keeps it.
- “Tomorrow” or “by Friday” count from when you spoke, on your clock then. Review shows the date, so you can move a deadline that has passed.
- If opening fails again, the inbox keeps the furthest step it reached, for example the words instead of the recording.
- A spoken question waits until its answer has been printed. It is asked in the project saved with it, without the `--all` you may have given.

### If Taskwarrior reports an error

Taskwarrior can save a change and still report an error, for example when a hook that syncs your tasks after each command fails. taskvoice then reads the task back and decides from what it finds.

| What the task shows | What taskvoice does |
| --- | --- |
| The change | Counts it as saved, so you can undo it, and warns "Taskwarrior saved this change but reported an error", with Taskwarrior's message |
| No change | Counts it as refused. The items not saved wait in the inbox |
| The requested values were already there | Warns and has nothing to undo, for example when you start a task that is already active |
| Something else, or the task cannot be read | Does not know what happened. [Check the task](#if-a-write-might-have-succeeded) before repeating anything |

Undo works the same way: a reversal Taskwarrior saved despite an error counts as reverted and comes with a warning. Fix the hook separately, using the message in the warning.

taskvoice adds a new task together with its notes (the transcript, `git:` and others) in one `task import`, so an `on-add` hook sees the notes as part of the new task. A hook that refuses the task refuses its notes with it.

A hook can also change a value while the change is saved. The receipt then shows what Taskwarrior stored, with a warning such as "Taskwarrior now shows another project than requested". Undo checks the same after it has put the earlier values back.

### If a write might have succeeded

Taskwarrior can save a change and still answer too late, or taskvoice can be stopped while it saves. The inbox then leaves that part out, so that nothing is saved twice, and `taskvoice inbox --list` warns about it even when the list is empty. For example:

```text
⚠ A save was interrupted: check in Taskwarrior what of it is there. The words are in PATH; the inbox leaves it out, so that nothing is saved twice.
```

The warning names one of these, in the [state directory](privacy.md#what-is-stored-on-your-machine):

| File or directory | What to check |
| --- | --- |
| `failed/*.items.json.uncertain` | One change without a clear answer. Look at the task it names, or for a matching new task in the capture's project |
| `failed/*.committing` | taskvoice was stopped while it saved a capture from the inbox. Some or all of it may be saved |
| `processing/ID/commit-started` | taskvoice was stopped while it saved a new capture. The words or the recording beside it may be saved already |

1. Compare the words with your open tasks, completed tasks and notes.
2. Add what is missing by hand, for example with `taskvoice add`. Items the inbox still lists were not saved: open them there.
3. Keep the file until you are sure that nothing is missing. Then you can delete it.

Do not move a file back into the inbox or record the capture again: both can save tasks twice.

## When something fails

taskvoice keeps a copy of what you say or type until you save or discard the capture. If the copy cannot be written, taskvoice warns and goes on. A recording in which nothing was heard is not kept.

| What fails | What waits in the inbox | What the list says |
| --- | --- | --- |
| Transcribing | The recording | the speech server could not transcribe it |
| Sorting your words into tasks, with `--yes` or the hotkey | The words | the language model could not sort it into tasks |
| The same, when you [keep the words for later](capture.md#when-the-model-cannot-sort-a-capture) or close the terminal | The words | the language model could not sort it into tasks |
| Review, for example because the terminal fails | The words | Review failed |
| Taskwarrior refuses every item | The items as you left them in Review. With `--yes`, the words | Taskwarrior refused it |
| Taskwarrior refuses an item after it saved others | The items that were not saved | Taskwarrior saved only part of it |
| Taskwarrior answers too late | The items not tried yet. [Check the one in doubt](#if-a-write-might-have-succeeded) | Taskwarrior saved only part of it |
| You close the terminal before saving, or press <kbd>Ctrl</kbd>+<kbd>C</kbd> in [plain mode](keys.md#plain-mode) | The words, or the recording if it was not transcribed yet | interrupted |
| taskvoice crashes or is killed before saving | The same, from the next time you run `taskvoice inbox` | interrupted |

**Audio files are not copied.** If transcribing a `--file` fails, run the command again with the same file. Once it is transcribed, its words are kept like any others.

**Spoken `ask` questions** are kept only when transcribing them fails.

<details>
<summary>How taskvoice handles temporary errors, locks and microphone loss</summary>


- **Servers.** taskvoice repeats a request a few times after a temporary error, such as a dropped connection or a busy server. A refused connection or an unknown host name is reported at once.
- **Hooks that hang.** Every Taskwarrior and Git call has a time limit, so a hook that never ends cannot freeze taskvoice.
- **Several at once.** taskvoice can run in several terminals, from the hotkey and from a coding agent at the same time. Two of them never open the same capture.
- **Microphone loss.** If the microphone stops working, the recording ends with a note and taskvoice goes on with what it has.
- **Meetings** keep their own files. See [Record and summarize meetings](meetings.md#when-writing-tasks-fails).

</details>

Next: [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md) · [Privacy and your data](privacy.md)
