# Undo changes and recover failed captures

Choose a recovery step based on what you know about the last write.

| What happened? | First step |
| --- | --- |
| The receipt shows a change I want to reverse | [Preview undo](#preview-and-undo) |
| Undo stops at a task I edited since | [Skip the conflicting changes](#skip-conflicting-changes) |
| Taskwarrior or one of its hooks reported an error | [Check what was saved](#if-taskwarrior-reports-an-error) |
| The command stopped or I lost the receipt | [Check Taskwarrior before repeating anything](#if-a-write-might-have-succeeded) |
| A capture failed or only some items were saved | [List the saved inputs](#retry-a-saved-capture) |
| I want to know what taskvoice kept | [Look up the failure stage](#when-something-fails) |
| A meeting was interrupted | [Check the meeting session](meetings.md#when-writing-tasks-fails) |

## Preview and undo

Undo acts on the **newest recorded batch across all projects**. It runs without a confirmation prompt. If the receipt says undo is unavailable, the next batch can belong to an earlier command.

1. Preview the changes. This checks current values and reports conflicts or skipped items without modifying tasks or the journal.

   ```bash
   taskvoice undo --dry-run
   ```

   In this example the newest batch is a typed capture with three changes.

   ```text
   Preview: undo would revert 3 changes from your typed capture (just now):
     - reopen task: Fix the tokenizer test
     - remove finding: LoRA rank 16 matched full fine-tuning
     - delete task: Submit camera-ready by Friday
   ```

   Each line says what undo would do to one change. A number is the one the task has now; a completed task has none until it is open again. If a change is in another project than the one you are in, the first line names it, as in `1 change in paper`. A change that left its task as it was says "nothing to revert". Add `--verbose` to also see the batch ID.

2. Only if the preview matches what you want to reverse, apply the undo.

   ```bash
   taskvoice undo
   ```

   A successful receipt starts with `✓ Reverted` and lists the same changes. If anything failed, [check the remaining changes](#if-undo-partly-fails).

3. Optional: to go further back, preview again before each undo.

![taskvoice undo --dry-run previews reverting 3 changes from a typed capture: delete the task Send draft, remove the finding Editor needs a PDF, and reopen the task Prepare figures. taskvoice undo then reports Reverted 3 changes with the same three lines in the past tense, naming the reopened task as #5.](assets/undo.png)

Here a typed capture saved with `--yes` added a task and a finding and completed a task; the preview and the undo name the same three changes.

A batch can be all items from a capture, hotkey, retry or meeting. A single `add`, `note` or `done`, an action in Today or Triage, or a coding agent’s write is one step. Undo does not restore files removed by `meeting delete` or `retry --drop`, or undo `install --apply`.

[Undo history](privacy.md#what-is-stored-on-your-machine) is limited. For scripts, [JSON results](scripting.md#undo-results) list reversals in the original item order.

## What undo reverses

| Committed change | How undo reverses it |
| --- | --- |
| New task or finding | Deletes it if its recorded details still match |
| Completed task | Restores its previous status and start time and removes its closing note |
| Deleted task from `today` or `triage` | Restores its previous status and start time |
| Start or stop | Restores the previous start time, or clears it |
| Annotation | Removes the matching note if Taskwarrior can identify it uniquely |
| Snooze | Restores the previous wait date |
| Update | Reverses only the fields and tags that changed and removes any note it added |

For example, undoing a priority change preserves a title or tag you edited later in Taskwarrior. If you changed that priority again, undo reports a conflict. If you already restored its original value, undo leaves it alone.

### If undo partly fails

taskvoice reverses the items in reverse order. A conflict or failed command stops earlier changes to that same task. Other tasks can still be reverted. The receipt lists every change and gives the reason for each one it did not revert, and the command exits with an error. It still updates the project's [Markdown file](projects.md#per-repository-settings), if you have one. With `--json`, `complete` is `false` and each change has its own status ([JSON results](scripting.md#undo-results)).

In this example a task was renamed after the capture created it.

```text
Reverted 2 of 3 changes from your typed capture (just now):
  - reopened #1: Fix the tokenizer test
  - removed finding: LoRA rank 16 matched full fine-tuning
  - delete task: Submit camera-ready by Friday
    not reverted: undo conflict for task 4873b3d3-0f8a-4ca5-b1e3-150ef8a669da: Task has changed since creation. Refusing to delete it
```

The journal keeps unfinished work. For example, if taskvoice reopens a task but fails to remove the closing note, the next undo retries the note removal alone.

Run `taskvoice undo --dry-run` to inspect the remaining changes. Check the affected tasks in Taskwarrior before retrying. taskvoice coordinates its own writes, but other programs can edit the database between the check and the reversal.

Older journal entries may lack the expected result of a change. taskvoice reads them without a migration and skips changes it cannot verify. It also skips entries without a stable UUID. Running undo consumes skipped entries and reports them. If a commit reports that writing history failed, the change may already be in Taskwarrior and the next undo may belong to a different batch. Check the tasks and the preview before taking further action.

### Skip conflicting changes

Undo always starts with the newest batch, so a change that conflicts with a task's current state blocks every older batch. If you want to keep those tasks as they are now, drop the conflicting changes from undo history.

1. Preview what would be reverted and what would be dropped.

   ```bash
   taskvoice undo --dry-run --skip-conflicts
   ```

2. Only if the preview matches what you want, apply it.

   ```bash
   taskvoice undo --skip-conflicts
   ```

taskvoice reverts what it still can, names each dropped change, and leaves those tasks unchanged. **Dropping a change is permanent.** A change whose reversal failed for another reason, for example because Taskwarrior refused the command, stays in undo history. Without `--skip-conflicts`, undo never drops anything.

## Retry a saved capture

`taskvoice status` and `taskvoice doctor` tell you when captures are waiting. [What taskvoice saves](#when-something-fails) depends on where a capture stopped.

1. List saved captures. Read the warnings even if the list is empty.

   ```bash
   taskvoice retry --list
   ```

   Example output for a saved transcript follows. In a narrow terminal, a long row continues on the next one, and the start of your words is cut with `…`.

   ```text
   ◆ Saved failed captures (1 saved in /Users/you/.local/state/taskvoice/failed)
     [transcript] 20261210-204418-578-0ddd92.txt  the language model could not structure it · proj:paper
         Email the reviewers by Friday and book the room
     `taskvoice retry` takes the newest, `taskvoice retry NAME` a given one
   ```

   Each entry shows what was saved (`audio`, `transcript`, `items` or `question`), its name, the step that failed and the project, then the start of your words on a second line (none for a recording, which has no words yet). `--json` gives the same as `name`, `step` and `preview`, next to the full `path` and the saved `meta` with its `stage`.

2. If the newest capture is the one you want, retry it.

   ```bash
   taskvoice retry
   ```

   To retry a specific one instead, give its name. `NAME` is the file name from the list, or enough of its start to be unique, such as `20261210-2044`.

   ```bash
   taskvoice retry NAME
   ```

3. Check what’s left to save on the Review screen. Press <kbd>Enter</kbd> to save those items. Leaving Review keeps the saved input; `taskvoice retry NAME --drop` deletes it.

After a successful commit, taskvoice removes the saved copy. Adding `--yes` skips Review and **applies the changes immediately**, except for a capture saved with [clipboard text](capture.md#attach-the-clipboard), which stays queued for Review. `taskvoice retry --dry-run` prints what the capture proposes instead and keeps it queued ([Preview a capture](scripting.md#preview-a-capture)).

### What retry picks up

| Saved | Retry continues with |
| --- | --- |
| Audio | Transcription, structuring and Review |
| Transcript | Structuring and Review, without recording or transcribing again |
| Items (the rest of a partly committed capture, or a reviewed capture Taskwarrior refused) | Review, with only the items that were not committed, as you left them in Review |
| Question (a spoken `ask` question) | Transcribing and answering the question |

- Retry uses the default project (including no project, when the original capture was global), directory and `-i` instructions saved with the capture. `-p PROJECT`, `--no-project` and `-i TEXT` override the defaults for this run. An [explicit project on a saved item](projects.md#turn-it-off) still applies. Instructions from the config file and the repository apply as usual (unless `--no-project` or a global capture turns repository detection off).
- Words such as “tomorrow” or “by Friday” count from when you spoke: the date and time on your clock then, even if you retry days later or in another time zone. Review shows the resulting date, so you can see a deadline that has already passed and move it. Captures saved by taskvoice 0.1.1 or earlier have no saved capture time and use the time they were saved, then the time in the file name, then the file's modification time.
- Before it lists or retries anything, `retry` recovers microphone captures interrupted before the first task write (not with `--dry-run`). It reports recordings and saved inputs that require [a manual check](#if-a-write-might-have-succeeded) separately.
- Leaving Review keeps the saved input. After a confirmed failure, a more useful copy can replace the original. For example, a successful transcription can replace the audio. After a partial commit only outstanding items go back into the queue.
- A damaged metadata file blocks replay because it can change which project gets the tasks or whether a recording was a question. Older saves with no metadata file still use the current context.
- Re-recording (<kbd>r</kbd>) is not available when retrying.

### If Taskwarrior reports an error

Taskwarrior can save a change and still report an error, for example when a hook that syncs your tasks after each command fails. taskvoice then reads the task back and decides from what it finds.

| What the task shows | What taskvoice does |
| --- | --- |
| The change | Counts it as saved, records it for undo and warns "Taskwarrior saved this change but reported an error", quoting Taskwarrior's message. Retry does not repeat it |
| No change | Counts it as rejected. A capture keeps the outstanding items for `retry` |
| The requested values were already there | Warns and records nothing to revert, for example when you start a task that is already active |
| Something else, or the task cannot be read | Treats the outcome as uncertain. [Check the task](#if-a-write-might-have-succeeded) before repeating anything |

Undo works the same way: a reversal Taskwarrior saved despite an error counts as reverted and comes with a warning. Fix the hook separately, using the message in the warning.

taskvoice adds a new task together with its notes (the transcript, `git:` and other annotations) in one `task import`, so an `on-add` hook sees the notes as part of the new task. A hook that refuses the task refuses its notes with it, and the item stays for `retry`.

A hook can also change a value while the change is saved. The receipt then shows what Taskwarrior stored, with a warning such as "Taskwarrior now shows another project than requested". Undo checks the same after it has put the earlier values back.

### If a write might have succeeded

A timeout can occur after Taskwarrior has already changed a task. Run `taskvoice retry --list` and check stderr even when the list is empty. taskvoice keeps the following evidence outside the queue.

| File or directory | What to check |
| --- | --- |
| `failed/*.items.json.uncertain` | One operation lacked a definitive response. Check the target UUID or look for a matching new task in the original project. |
| `failed/*.committing` | A saved input was taken out of the queue before a write. The process stopped, the outcome is uncertain, or cleanup failed. Some or all of it may have succeeded. |
| `processing/<id>/commit-started` | The recording's owner stopped after reaching the commit step. Its recording or transcript may cover changes already made. |

Compare the evidence with the actual tasks, completed tasks and annotations. Retry only the outstanding items listed in the queue. Apply any other confirmed missing change individually. Keep the evidence until you can account for the whole capture. Replaying a whole recording or moving a file back into the queue can duplicate work.

### Drop a saved capture

**Dropping a saved capture is permanent.** Check the list first. On a terminal, `taskvoice retry --drop` shows the newest saved capture with the start of its words and asks for confirmation. Pressing <kbd>Enter</kbd> keeps it.

Supplying `NAME` from the list to `taskvoice retry NAME --drop` selects a specific capture without this prompt. In a script or with `--json` you must name the capture or use `--yes` to drop the newest one. [Saved captures](privacy.md#what-is-stored-on-your-machine) stay on disk until retried successfully or dropped.

### Failed spoken questions

A spoken `ask` question whose transcription failed is saved as `[question]`. `taskvoice retry` asks it again and prints the answer. It never turns it into tasks and needs no `--yes`. It stays saved until a nonempty answer has been printed. A reasoning-only response leaves it available for retry. The question is asked in the project saved with it. The original `--all` option does not carry over.

## When something fails

**Microphone captures.** taskvoice tries to save a recording in the state directory before transcription. If that fails, it warns and continues. It is deleted once the capture is committed, or when you discard or re-record it. A recording dropped as silent ("Nothing heard") is not saved. Spoken `ask` questions are saved only if transcription fails, not before sending and not on a signal.

Use the stage in `taskvoice retry --list` to see what happened.

| What fails | What is kept for `retry` | Stage in `retry --list` |
| --- | --- | --- |
| Transcription (speech-to-text server error) | The recording | `asr` |
| The LLM request fails, or its reply stays unusable, on a `--yes` or hotkey capture | The transcript ([without `--allow-fallback`](capture.md#when-the-llm-cannot-structure-a-capture)) | `llm` |
| The same in an interactive capture, when you choose **save for later** or close the terminal | The transcript ([Capture and review](capture.md#when-the-llm-cannot-structure-a-capture)) | `llm` |
| The same, when you review the words as one task instead | Nothing until you confirm; then as any reviewed capture | none |
| Structuring or Review hits an error (for example, the terminal fails) | The transcript | `review` |
| Taskwarrior rejects the batch before anything is applied, after Review | The items as you confirmed them, with your edits and the transcript, in place of the recording or saved capture they came from | `commit` |
| The same with `--yes` | The transcript, or the typed text (a retried saved capture stays as it was) | `commit` |
| Taskwarrior rejects a write after earlier changes succeeded | Only the items that were not committed | `commit_partial` |
| A write times out with an unknown outcome | Only later, unattempted items. [Check the uncertain write](#if-a-write-might-have-succeeded) separately. | `commit_partial` if items remain |
| An interrupt before commit, such as closing the terminal or pressing <kbd>Ctrl</kbd>+<kbd>C</kbd> during a [plain-mode](keys.md#plain-mode) capture | The transcript if transcription had finished, else the recording | `interrupted` |
| taskvoice crashed or was killed after saving the recording and before commit | The same. The next `taskvoice retry` recovers it | `interrupted` |
| An unexpected internal error before the commit | The transcript if there is one, else the recording | `error` |
| Transcribing a spoken `ask` question | The question's recording | `ask_asr` |

**Audio files and typed text are not copied.** With `--file` or `taskvoice text`, a failed Taskwarrior write can save the transcript, text or remaining items. If the command stopped before commit, you can run it again with the same input. If you lost the receipt or the process stopped during a write, check Taskwarrior first.

<details>
<summary>How taskvoice handles temporary errors, locks and microphone loss</summary>


- **Network hiccups.** Requests to the speech-to-text and LLM servers are retried a few times on temporary errors, such as a dropped connection or an overloaded server, within the configured timeout. A refused connection or a host name that does not resolve is reported at once.
- **Deadlines.** Every Taskwarrior and Git call has a deadline, so a hung hook cannot freeze taskvoice.
- **Locks.** Undo history, timing metrics, saved captures and the hotkey worker use lock files, so parallel runs, including the MCP server, do not corrupt each other's state, and two `retry` runs never process the same capture.
- **Microphone loss.** If the microphone stops working during a recording, the recording stops with a note, and taskvoice continues with the audio captured so far.
- **Hotkey captures** follow the same rules. Their failures wait in `taskvoice retry --list` ([Global hotkey](integrations.md#global-hotkey)).
- **Meetings** keep their own session. See [Record and summarize meetings](meetings.md).

</details>

Next: [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md) · [Privacy and your data](privacy.md)
