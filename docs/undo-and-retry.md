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

3. Optional: run `taskvoice undo` again to go one more step back.

How undo works:

- It reverts the newest change first, across all projects, not only the repository you are in. Each run goes one step further back.
- One step is everything one command committed: all items of a capture, one `add`, `note` or `done`, one action in `today` or `triage`, or one coding-agent tool call.
- It covers the task changes made by captures (including hotkey captures, `retry` and meeting tasks), `add`, `note`, `done`, `today`, `triage` and the coding-agent (MCP) tools.
- It does not cover file operations: `meeting delete`, `retry --drop` and `install --apply` cannot be undone.
- It does not ask for confirmation, so use `--dry-run` when unsure.
- The undo history keeps a long but limited list of recent changes ([Privacy and your data](privacy.md)).

## What undo reverses

| Committed change | How undo reverses it |
| --- | --- |
| New task | Deleted |
| New finding | Deleted |
| Completed task | Back to pending, any closing note removed, and restarted if it was active |
| Deleted task (from `today` or `triage`) | Back to pending, and restarted if it was active |
| Start or stop | Reversed |
| Annotation | Removed |
| Snooze (from `today`, `triage` or a coding agent) | Previous wait date restored |
| Update | Previous description, project, dates, priority and tags restored, and any note it added removed |

### If undo partly fails

Undo tries every item of the step, even when one fails (for example, because a task was purged). It then reports an error and keeps only the items that failed, so running `taskvoice undo` again retries just those.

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
- Before it lists or retries anything, `retry` recovers captures left behind by a crash and prints "Recovered interrupted capture".
- If you discard Review during a retry, or the retry fails, the capture stays saved. When Taskwarrior writes fail during a retry, what was not committed replaces the old copy, for example a transcript replaces the audio.
- Re-recording (<kbd>r</kbd>) is not available when retrying.

### Drop a saved capture

```bash
taskvoice retry NAME --drop
```

Without `NAME`, `retry --drop` shows the newest saved capture and asks for confirmation on a terminal (default no); in scripts or with `--json`, pass a `NAME` from `retry --list` or `--yes`. A dropped capture cannot be brought back. Saved captures are never cleaned up automatically ([Privacy and your data](privacy.md)).

### Failed spoken questions

A spoken `ask` question whose transcription failed is saved as `[question]`. `taskvoice retry` asks it again and prints the answer; it never turns it into tasks and needs no `--yes`. It is removed once answered. The question is asked in the project saved with it: whether you used `--all` is not saved.

## When something fails

**Voice captures are saved before they are sent.** A microphone capture is written to the state directory before transcription (if writing the safety copy fails, taskvoice warns and continues). It is deleted once the capture is committed, or when you discard or re-record it. A recording dropped as silent ("Nothing heard") is not saved. Spoken `ask` questions are saved only if transcription fails, not before sending and not on a signal.

What `taskvoice retry` gets when a capture fails:

| What fails | What is kept for `retry` | Stage in `retry --list` |
| --- | --- | --- |
| Transcription (speech-to-text server error) | The recording | `asr` |
| The LLM request fails, or its reply stays unusable | Nothing: the transcript becomes one task with a warning ([Capture and review](capture.md)) | none |
| Structuring or Review hits an error (for example, the terminal fails) | The transcript | `review` |
| Every Taskwarrior write fails | The transcript, or the typed text | `commit` |
| Some Taskwarrior writes fail | Only the items that were not committed | `commit_partial` |
| SIGTERM or SIGHUP, for example the terminal was closed | The transcript if transcription had finished, else the recording | `interrupted` |
| taskvoice crashed or was killed after saving the recording | The same; the next `taskvoice retry` recovers it | `interrupted` |
| An unexpected internal error before the commit | The transcript if there is one, else the recording | `error` |
| Transcribing a spoken `ask` question | The question's recording | `ask_asr` |

**Audio files and typed text are not copied.** With `--file` or `taskvoice text`, only failed Taskwarrior writes save something: the transcript or text, or the remaining items. After any other failure, including a signal, run the command again with the same file or text.

More safeguards:

- **Network hiccups.** Requests to the speech-to-text and LLM servers are retried a few times on temporary errors, such as a dropped connection or an overloaded server, within the configured timeout.
- **Deadlines.** Every Taskwarrior and Git call has a deadline, so a hung hook cannot freeze taskvoice.
- **Locks.** Undo history, timing metrics, saved captures and the hotkey worker use lock files, so parallel runs, including the MCP server, do not corrupt each other's state, and two `retry` runs never process the same capture. On non-Unix systems some of these locks are not used ([Known limitations](troubleshooting.md#known-limitations)).
- **Microphone loss.** If the microphone stops working during a recording, the recording stops with a note, and taskvoice continues with the audio captured so far.
- **Hotkey captures** follow the same rules; their failures wait in `taskvoice retry --list` ([Global hotkey](integrations.md#global-hotkey)).
- **Meetings** keep their own session; see [Record and summarize meetings](meetings.md).

Next: [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md) · [Privacy and your data](privacy.md)
