# Record and summarize meetings

For anyone who runs meetings or calls: record one live, or summarize a recording or transcript, get a Markdown summary, and turn its action items into tasks.

A meeting uses the same speech-to-text and LLM servers as a capture. It is filed under the project of the repository you start it in ([How the project is chosen](projects.md#how-the-project-is-chosen)). `meet` is a short alias for `meeting`.

## Record a meeting live

1. Change into the repository the meeting belongs to.
2. Start recording:

   ```bash
   taskvoice meeting --title "Weekly sync" -a "Ana,Ben"
   ```

   Both options are optional:

   - Without `--title`, the LLM picks a title.
   - Attendee names (comma-separated, or `-a` repeated) help speech-to-text spell them and help the LLM assign tasks to people.
3. Optional: press <kbd>m</kbd> to bookmark the current moment.
4. Optional: press <kbd>b</kbd> to bookmark it with a label. Type the label, then press <kbd>Enter</kbd> to save it or <kbd>Esc</kbd> to drop it.
5. Optional: press <kbd>Space</kbd> to pause, and again to resume.
6. Press <kbd>Enter</kbd> to finish. taskvoice transcribes what is left, writes the summary, saves it as a Markdown file and prints a summary card.
7. Check the proposed tasks on the [Review screen](capture.md#the-review-screen), then press <kbd>Enter</kbd> to commit them, or discard them. Either way the summary stays saved.

<kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> during the recording throws the whole meeting away; a longer recording asks you to confirm first ([Discarding](keys.md#discarding)).

### Live transcription and chunks

- The recording is split into chunks of about `meeting.chunk_secs` each. When the microphone sample rate or configured chunk length would require too much memory, taskvoice uses shorter chunks.
- Taskvoice limits how much audio waits in memory for the disk writer. If the writer falls too far behind, recording stops early. Taskvoice sends the last partial chunk to the writer, lets it finish saving the queued audio and warns you about the early stop. Check that the summary covers the end of the meeting.
- While `meeting.live_transcribe` is on (the default), each finished chunk is transcribed in the background as you talk, so little is left to do when you stop.
- Taskvoice removes chunk audio after saving a complete transcript unless you set `meeting.keep_audio` or `--keep-audio`. If removal fails, taskvoice warns you and keeps the file associated with its transcript so it will not be transcribed twice.
- If transcription fails or all the audio is silent, saved chunks stay on disk. `meeting reprocess` can retry a failed transcription when the audio is still there. A missing chunk or audio that could not be encoded or written cannot be recovered from the session.
- A live recording stops by itself at `meeting.max_duration_secs` (`0` means no limit). WAV files passed with `--file` are checked against the same limit.

The defaults are in [`config.example.toml`](../config.example.toml); [Configuration](configuration.md) explains how to change them.

## Summarize a recording or a transcript

```bash
taskvoice meeting --file CALL_AUDIO
taskvoice meeting --transcript NOTES_FILE
cat NOTES_FILE | taskvoice meeting --transcript - --no-tasks
taskvoice meeting --transcript NOTES_FILE --no-tasks
```

`CALL_AUDIO` is the path to a recording. `NOTES_FILE` is a plain-text transcript or notes file.

- WAV files are split into chunks and transcribed piece by piece, and are checked against `meeting.max_duration_secs`. Other formats, such as m4a or mp3, go to the server in one request, so very long compressed files depend on your server's upload limits.
- `--transcript` skips speech-to-text. `-` reads the transcript from stdin. Because piping stdin leaves no terminal for Review, pass `--no-tasks` or `--yes` when piping a transcript that may yield tasks.
- `--no-tasks` saves the summary and skips Review.

## What the summary contains

The Markdown file starts with the title and one line with the date, the duration when it is known, the project, the attendees and the meeting ID. These sections follow, each left out when it would be empty:

- Executive Summary
- Key Decisions
- Discussion Topics
- Action Items & Findings
- Open Questions
- Bookmarks, with their time in the recording
- Transcript, the full text

Very long transcripts are summarized in sections first, and the section summaries are then combined.

The file holds the whole transcript, so think before you share or commit it ([Privacy and your data](privacy.md)).

Example output (headings and a few lines from a real summary file):

```markdown
# Weekly sync

_Date: 2026-12-10 21:44 +01:00 · Project: paper · Attendees: Ana, Ben · ID: 20261210-204403-2f0853_

## Executive Summary

Weekly sync on the paper project reviewed baseline performance and next steps. …

## Key Decisions

- Keep the old tokenizer for the camera-ready version despite the suspected tokenizer change causing the two-point accuracy drop.

## Discussion Topics

### Baseline accuracy drop on new data split

- Baseline rerun on the new data split finished last night; accuracy dropped by two points.

## Action Items & Findings

- **[Finding]** Tokenizer change suspected as the cause of the two-point accuracy drop in the baseline rerun on the new data split; old tokenizer retained for camera-ready. (P:M · #paper)

## Open Questions

- Do we report the LoRA results in the main table or the appendix? Decision deferred to next week.

## Transcript

…
```

### Where the file goes

The first of these that is set wins:

1. `-o PATH`: taskvoice writes exactly that file, overwriting it if it already exists.
2. `meetings_dir` in the repository's `.taskvoice.toml` ([Per-repository settings](projects.md#per-repository-settings)).
3. `meeting.dir` in your config file.
4. The `meetings` folder in the taskvoice state directory ([Privacy and your data](privacy.md) says where that is).

Without `-o`, files are named after the date and title, for example `2026-12-10_weekly-sync.md`. Taskvoice adds a number if the name is already taken.

Before reusing or deleting a saved note, taskvoice checks the meeting ID in its header and refuses symbolic links. A repository-configured note must still be inside its original repository. If you have replaced the file or changed the header, use `meeting reprocess MEETING_ID -o NEW_PATH` to choose another file. You can delete the session and leave the file alone by omitting `--delete-markdown`.

## Tasks from a meeting

- The LLM proposes new tasks, findings and changes to open tasks, for example completing a task the meeting reports as done. They go through the same Review screen as a capture.
- Each new task and finding is annotated `meeting: TITLE (FILE)`, so you can find the summary it came from. Meetings never attach the transcript to tasks.
- `--log-summary` also proposes a one-line summary as a finding tagged `meeting`. If the LLM is unavailable, the transcript and a warning are saved. The warning never becomes a finding. Reprocess the meeting once the LLM is working again.
- Use `taskvoice undo` to reverse recorded changes, newest first across all projects. Check the receipt for changes that cannot be undone.
- If Taskwarrior could not supply all the workspace data, the note warns you. Check the proposed items against your tasks before accepting them.

### When writing tasks fails

The summary stays saved. Choose the recovery step that matches the reported outcome.

| Outcome | What to do |
| --- | --- |
| The first write failed before any tasks changed | Run `taskvoice meeting reprocess MEETING_ID` to propose the tasks again. |
| Some tasks were committed | Check `taskvoice retry --list`. Use [retry](undo-and-retry.md) to commit the saved remainder. If saving the remainder failed, compare the summary with Taskwarrior before adding anything manually. |
| A write may have reached Taskwarrior | Check Taskwarrior first. Automatic recommit is disabled. A retry may still contain items that were never attempted. |
| Taskvoice reports a busy meeting | Wait for the active recording, reprocess, retry or deletion to finish, then check `meeting show` before trying again. |

Resolve a saved remainder before deleting the meeting or using `--recommit`. Use `taskvoice retry NAME --drop` only if you want to discard that remainder. `NAME` comes from `taskvoice retry --list`.

## Manage saved meetings

```bash
taskvoice meeting list
taskvoice meeting show latest --transcript
taskvoice meeting reprocess MEETING_ID -i "focus on action items"
taskvoice meeting delete MEETING_ID --delete-markdown
```

`MEETING_ID` is an ID copied from `taskvoice meeting list`. IDs look like `20261210-143000-a1b2c3` (date, time, random suffix), and any unique leading part works, such as `20261210-1430`. `show` and `reprocess` default to `latest`.

- `list` (alias `ls`) shows the project's meetings with ID, date, duration, title, status and the number of items proposed. `--all` covers every project, and `-n N` limits the rows.
- `show` prints a saved summary. `--transcript` adds the transcript, and `--raw` prints plain Markdown. With `--json`, the full transcript is always included in the output.
- `reprocess` transcribes chunks that failed or were never transcribed, writes a new summary and rewrites the meeting's summary file.
  - It skips task creation if the meeting has already committed tasks, even when Taskwarrior returned no UUID. Adding `--recommit` lets you review the proposals again and can create duplicates.
  - It keeps the original project, including a global meeting. `--all` broadens the lookup. To change the project, use `-p PROJECT` or `--no-project` for a global meeting.
  - If the LLM fails while reprocessing a meeting that already has a summary, that summary and its file are kept.
  - `-i` adds instructions for the summary, as for captures ([Custom instructions](configuration.md#custom-instructions)).
- `delete` (alias `rm`) removes the saved meeting, including its stored transcript and audio, after asking you to confirm. `--delete-markdown` also removes the summary file. Without a terminal to ask on, it needs `--yes`. `taskvoice undo` cannot bring a deleted meeting back.
- Inside a repository, these commands look only at the current project's meetings unless you add `--all`. Outside a repository, they cover every project anyway.
- Their options go after the subcommand name, as in `taskvoice meeting list --all`. Options of `meeting` itself, such as `--title` or `--file`, cannot be combined with a subcommand.

## Resume after a cancel

If you press <kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> while a meeting is being transcribed or summarized, the meeting is kept and taskvoice prints its ID. Finish it later:

```bash
taskvoice meeting reprocess MEETING_ID
```

## From scripts

`meeting` does not check for a terminal before it starts. Without one, or with `--json`, it records or transcribes, saves the summary, and then refuses to commit the tasks (exit code 1). Pass `--yes` to commit them without review, or `--no-tasks` to skip them. See [Scripting, JSON output and exit codes](scripting.md).

With `meeting show --json`, check the chunk entries and `progress` alongside `status`. A partial transcript can have a successful summary. `progress.commit_pending` means a Taskwarrior write is in progress or still unconfirmed. `progress.pending_retry` means some tasks are awaiting retry.

## More options

`meeting` also takes `--device` (another microphone), `--chunk-secs`, `--no-live-transcribe`, `--keep-audio` and `-o`. `reprocess` accepts `--title`, `-a`, `-o`, `--no-tasks` and `--log-summary` to change a saved meeting. Run `taskvoice meeting --help` or `taskvoice meeting SUBCOMMAND --help` for details.

Next: [Daily commands](daily-use.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [How taskvoice picks a project](projects.md)
