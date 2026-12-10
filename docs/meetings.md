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

- The recording is split into chunks of about `meeting.chunk_secs` each.
- While `meeting.live_transcribe` is on (the default), each finished chunk is transcribed in the background as you talk, so little is left to do when you stop.
- Chunk audio is deleted once every chunk transcribes cleanly, unless `meeting.keep_audio` or `--keep-audio` is set. If any chunk fails (or all chunks are silent), chunk audio stays on disk until `meeting reprocess` succeeds or you delete the meeting.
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

Without `-o`, files are named after the date and title, for example `2026-12-10_weekly-sync.md`, and a new summary never overwrites an existing file; a number is added to its name instead.

## Tasks from a meeting

- The LLM proposes new tasks, findings and changes to open tasks, for example completing a task the meeting reports as done. They go through the same Review screen as a capture.
- Each new task and finding is annotated `meeting: TITLE (FILE)`, so you can find the summary it came from. Meetings never attach the transcript to tasks.
- `--log-summary` also proposes a one-line summary of the meeting as a finding, tagged `meeting`.
- Committed tasks can be taken back with `taskvoice undo`, which reverts the newest change first, across all projects; run it again to go further back.
- If the LLM cannot produce a summary, the file is still saved, with the transcript and a note. Run `meeting reprocess` once the LLM works again.
- If writing to Taskwarrior fails, the summary stays saved, and the error tells you how to finish:
  - Nothing was committed: `taskvoice meeting reprocess MEETING_ID` proposes the tasks again.
  - Only some items were committed: the rest wait in `taskvoice retry` ([Undo changes and recover failed captures](undo-and-retry.md)). Commit them from there, not with `reprocess`.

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
  - It proposes the tasks again, unless the meeting already committed tasks; add `--recommit` to propose them anyway.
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

## More options

`meeting` also takes `--device` (another microphone), `--chunk-secs`, `--no-live-transcribe`, `--keep-audio` and `-o`. `reprocess` accepts `--title`, `-a`, `-o`, `--no-tasks` and `--log-summary` to change a saved meeting. Run `taskvoice meeting --help` or `taskvoice meeting SUBCOMMAND --help` for details.

Next: [Daily commands](daily-use.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [How taskvoice picks a project](projects.md)
