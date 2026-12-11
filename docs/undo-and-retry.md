# Undo changes and recover failed captures

For daily users: take back recent changes with `taskvoice undo`, and finish captures that failed with `taskvoice retry`.

## Preview and undo

1. Optional: see what the next undo would revert:

   ```bash
   taskvoice undo --dry-run
   ```

   Example output:

   ```text
   ⚠ dry-run: Would revert 3 item(s) from batch 1b32fe4c via text:
     - Fix the tokenizer test
     - LoRA rank 16 matched full fine-tuning
     - Submit camera-ready by Friday
   ```

2. Revert it:

   ```bash
   taskvoice undo
   ```

   Example output:

   ```text
   ✓ Reverted 3 item(s) from batch 1b32fe4c via text:
     - Fix the tokenizer test
     - LoRA rank 16 matched full fine-tuning
     - Submit camera-ready by Friday
   ```

3. Optional: after a successful undo, run `taskvoice undo` again to go one step further back.

Undo uses the newest recorded batch across all projects. A batch includes everything one command committed, including captures from the hotkey, `retry` and meetings. It can also be one `add`, `note` or `done` command, one action in `today` or `triage`, or one coding-agent tool call. Undo runs without a confirmation prompt. File operations such as `meeting delete`, `retry --drop` and `install --apply` fall outside its scope.

Use `taskvoice undo --dry-run` to check the current task values before deciding. The preview names conflicts and skipped items without changing the tasks or the journal. Both preview and undo accept `--json`. Their `reversals` lists follow the original item order. The [history](privacy.md) has a size limit.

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

Taskvoice reverses the items in reverse order. A conflict or failed command stops earlier changes to that same task. Other tasks can still be reverted. The journal keeps unfinished work. For example, if Taskvoice reopens a task but fails to remove the closing note, the next undo retries the note removal alone.

Run `taskvoice undo --dry-run` to inspect the remaining changes. Check the affected tasks in Taskwarrior before retrying. Taskvoice coordinates its own writes, but other programs can edit the database between the check and the reversal.

Older journal entries may lack the expected result of a change. Taskvoice reads them without a migration and skips changes it cannot verify. It also skips entries without a stable UUID. Running undo consumes skipped entries and reports them. If a commit reports that writing history failed, the change may already be in Taskwarrior and the next undo may belong to a different batch. Check the tasks and the preview before taking further action.

## Retry a saved capture

When a capture fails, taskvoice saves what it needs to finish the capture later ([When something fails](#when-something-fails)). `taskvoice status` and `taskvoice doctor` tell you when captures are waiting.

1. List the saved captures:

   ```bash
   taskvoice retry --list
   ```

   Example output:

   ```text
   ◆ Saved failed captures (1 saved)
     [transcript] /Users/you/.local/state/taskvoice/failed/20261210-204418-578-0ddd92.txt  stage:commit · proj:paper
   ```

   Each line shows what was saved (`audio`, `transcript`, `items` or `question`), the file, the stage where it stopped, and the project.

2. Retry the newest one:

   ```bash
   taskvoice retry
   ```

   To retry a specific one instead, give its name. `NAME` is the file name from the list, or enough of its start to be unique, such as `20261210-2044`:

   ```bash
   taskvoice retry NAME
   ```

3. On the Review screen, press <kbd>Enter</kbd> to commit.

Once the capture is committed, its saved copy is removed. To commit without review, add `--yes`:

```bash
taskvoice retry NAME --yes
```

### What retry picks up

| Saved | Retry continues with |
| --- | --- |
| Audio | Transcription, structuring and Review |
| Transcript | Structuring and Review |
| Items (the rest of a partly committed capture) | Review, with only the items that were not committed |
| Question (a spoken `ask` question) | Transcribing and answering the question |

- Retry uses the project (including no project, when the original capture was global), directory and `-i` instructions saved with the capture. `-p PROJECT`, `--no-project` and `-i TEXT` override them for this run; instructions from the config file and the repository apply as usual (unless `--no-project` or a global capture turns repository detection off).
- Before it lists or retries anything, `retry` recovers microphone captures interrupted before the first task write. It reports recordings and saved inputs that require [a manual check](#if-a-write-might-have-succeeded) separately.
- Discarding Review keeps the saved input. After a confirmed failure, a more useful copy can replace the original. For example, a successful transcription can replace the audio. After a partial commit only outstanding items go back into the queue.
- A damaged metadata file blocks replay because it can change which project gets the tasks or whether a recording was a question. Older saves with no metadata file still use the current context.
- Re-recording (<kbd>r</kbd>) is not available when retrying.

### If a write might have succeeded

A timeout can occur after Taskwarrior has already changed a task. Run `taskvoice retry --list` and check stderr even when the list is empty. Taskvoice keeps the following evidence outside the queue.

| File or directory | What to check |
| --- | --- |
| `failed/*.items.json.uncertain` | One operation lacked a definitive response. Check the target UUID or look for a matching new task in the original project. |
| `failed/*.committing` | A saved input was taken out of the queue before a write. The process stopped, the outcome is uncertain, or cleanup failed. Some or all of it may have succeeded. |
| `processing/<id>/commit-started` | The recording's owner stopped after reaching the commit step. Its recording or transcript may cover changes already made. |

Compare the evidence with the actual tasks, completed tasks and annotations. Retry only the outstanding items listed in the queue. Apply any other confirmed missing change individually. Keep the evidence until you can account for the whole capture. Replaying a whole recording or moving a file back into the queue can duplicate work.

### Drop a saved capture

```bash
taskvoice retry NAME --drop
```

Without `NAME`, `retry --drop` shows the newest saved capture and asks for confirmation on a terminal (default no); in scripts or with `--json`, pass a `NAME` from `retry --list` or `--yes`. A dropped capture cannot be brought back. Saved captures are never cleaned up automatically ([Privacy and your data](privacy.md)).

### Failed spoken questions

A spoken `ask` question whose transcription failed is saved as `[question]`. `taskvoice retry` asks it again and prints the answer; it never turns it into tasks and needs no `--yes`. It stays saved until a nonempty answer has been printed. A reasoning-only response leaves it available for retry. The question is asked in the project saved with it: whether you used `--all` is not saved.

## When something fails

**Voice captures are saved before they are sent.** A microphone capture is written to the state directory before transcription (if writing the safety copy fails, taskvoice warns and continues). It is deleted once the capture is committed, or when you discard or re-record it. A recording dropped as silent ("Nothing heard") is not saved. Spoken `ask` questions are saved only if transcription fails, not before sending and not on a signal.

What `taskvoice retry` gets when a capture fails:

| What fails | What is kept for `retry` | Stage in `retry --list` |
| --- | --- | --- |
| Transcription (speech-to-text server error) | The recording | `asr` |
| The LLM request fails, or its reply stays unusable | Nothing: the transcript becomes one task with a warning ([Capture and review](capture.md)) | none |
| Structuring or Review hits an error (for example, the terminal fails) | The transcript | `review` |
| Taskwarrior rejects the batch before anything is applied | The transcript, or the typed text | `commit` |
| Taskwarrior rejects a write after earlier changes succeeded | Only the items that were not committed | `commit_partial` |
| A write times out with an unknown outcome | Only later, unattempted items. [Check the uncertain write](#if-a-write-might-have-succeeded) separately. | `commit_partial` if items remain |
| SIGTERM or SIGHUP before commit, for example the terminal was closed | The transcript if transcription had finished, else the recording | `interrupted` |
| taskvoice crashed or was killed after saving the recording and before commit | The same; the next `taskvoice retry` recovers it | `interrupted` |
| An unexpected internal error before the commit | The transcript if there is one, else the recording | `error` |
| Transcribing a spoken `ask` question | The question's recording | `ask_asr` |

**Audio files and typed text are not copied.** With `--file` or `taskvoice text`, only failed Taskwarrior writes save something: the transcript or text, or the remaining items. If the command stopped before commit, you can run it again with the same input. If you lost the receipt or the process stopped during a write, check Taskwarrior first.

More safeguards:

- **Network hiccups.** Requests to the speech-to-text and LLM servers are retried a few times on temporary errors, such as a dropped connection or an overloaded server, within the configured timeout.
- **Deadlines.** Every Taskwarrior and Git call has a deadline, so a hung hook cannot freeze taskvoice.
- **Locks.** Undo history, timing metrics, saved captures and the hotkey worker use lock files, so parallel runs, including the MCP server, do not corrupt each other's state, and two `retry` runs never process the same capture. On non-Unix systems some of these locks are not used ([Known limitations](troubleshooting.md#known-limitations)).
- **Microphone loss.** If the microphone stops working during a recording, the recording stops with a note, and taskvoice continues with the audio captured so far.
- **Hotkey captures** follow the same rules; their failures wait in `taskvoice retry --list` ([Global hotkey](integrations.md#global-hotkey)).
- **Meetings** keep their own session; see [Record and summarize meetings](meetings.md).

Next: [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md) · [Privacy and your data](privacy.md)
