# Record and summarize meetings

Use taskvoice to save a meeting as Markdown and decide which action items to add to Taskwarrior.

[Record live](#record-a-meeting-live) · [Use a file](#summarize-a-recording-or-a-transcript) · [Review tasks](#tasks-from-a-meeting) · [Find a meeting](#manage-saved-meetings) · [Recover](#when-writing-tasks-fails)

> **Before recording**, make sure participants agree to recording and processing. By default, audio goes to your speech-to-text server in chunks while you talk. The language model receives the transcript. The saved Markdown includes the full transcript, even with `--no-tasks` or if you discard the proposed tasks. [Check what leaves your machine](privacy.md#what-leaves-your-machine) and [where the file goes](#where-the-file-goes).

A meeting uses the [project](projects.md#how-the-project-is-chosen) you start it in. `meet` is a short alias for `meeting`.

## Record a meeting live

1. Change into the repository the meeting belongs to.
2. Start recording. You can omit the title and attendees.

   ```bash
   taskvoice meeting --title "Weekly sync" -a "Ana,Ben"
   ```

   - Without `--title`, the LLM picks a title.
   - Attendee names (comma-separated, or `-a` repeated) help speech-to-text spell them and help the LLM assign tasks to people.
3. Optional: press <kbd>m</kbd> to bookmark the current moment.
4. Optional: press <kbd>b</kbd> to bookmark it with a label. Type the label, then press <kbd>Enter</kbd> to save it or <kbd>Esc</kbd> to drop it.
5. Optional: press <kbd>Space</kbd> to pause, and again to resume.
6. Press <kbd>Enter</kbd> to finish. taskvoice transcribes what is left, writes the summary, saves it as a Markdown file and prints a summary card.
7. Check the proposed tasks on the [Review screen](capture.md#the-review-screen), then press <kbd>Enter</kbd> to commit them, or discard them. Either way the summary stays saved.

![The meeting screen for Weekly paper sync in the paper project at 23 minutes 57 seconds: a moving waveform, a level meter, the timer, chunks 11 of 11 transcribed, 3412 words, one bookmark, and the last words heard. A new chunk is saved and transcribed, and pressing m shows Bookmarked 24:02. After Enter, taskvoice transcribes the last chunk and summarizes 3660 words. The summary card shows the title, 24m 04s, the project, the summary, two key decisions with the times they were made, 05:12 and 21:05, an open question, and where the Markdown note was saved.](assets/meeting.gif)

This recording is simulated: taskvoice's own screens, drawn with made-up sound, words and summary instead of a microphone and servers, and a shortened note path. It shows the last seconds of a meeting. A chunk is saved and transcribed while you talk, <kbd>m</kbd> adds a bookmark, and after <kbd>Enter</kbd> the summary card lists the decisions, with the time each was made where the transcript shows it, and the open questions. Review of the proposed tasks follows the card.

<kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> during the recording cancels it. A longer recording [asks you to confirm first](keys.md#discarding). Any chunks already sent have reached the server.

### Live transcription and chunks

<details>
<summary>How audio is transcribed, kept and recovered</summary>

- The recording is split into chunks of about `meeting.chunk_secs` each. When the microphone sample rate or configured chunk length would require too much memory, taskvoice uses shorter chunks.
- taskvoice limits how much audio waits in memory for the disk writer. If the writer falls too far behind, recording stops early. taskvoice sends the last partial chunk to the writer, lets it finish saving the queued audio and warns you about the early stop. Check that the summary covers the end of the meeting.
- While `meeting.live_transcribe` is on (the default), each finished chunk is transcribed in the background as you talk, so little is left to do when you stop.
- Each chunk goes to the server with your vocabulary, the attendees and the last 220 characters of the chunk before it, so a sentence cut at the boundary and names said earlier carry over. While you record, chunks go one after the other. What is left when you stop, a `--file` and a reprocess go out up to `meeting.asr_concurrency` at a time (default 2). A chunk whose predecessor is still at the server goes without that text rather than with older text, so two at a time leave one chunk of a long file without it, and a file of two chunks still goes one after the other. A chunk sent behind another gets that one's time on top of its own, so a server that works through requests one at a time does not run into the limit. Set `meeting.asr_concurrency = 1` if your server cannot hold two requests at once. `asr.command` always runs one chunk at a time.
- taskvoice removes chunk audio after saving a complete transcript unless you set `meeting.keep_audio` or `--keep-audio`. If removal fails, taskvoice warns you and keeps the file associated with its transcript so it will not be transcribed twice.
- If transcription fails or all the audio is silent, saved chunks stay on disk. `meeting reprocess` can retry a failed transcription when the audio is still there. A missing chunk or audio that could not be encoded or written cannot be recovered from the session.
- A live recording stops by itself at `meeting.max_duration_secs` (`0` means no limit). WAV files passed with `--file` are checked against the same limit.

`taskvoice config example` prints the defaults. [Configuration](configuration.md) explains how to change them.

</details>

### Record what the computer plays

For a call on this computer, `--system-audio` records what the computer plays, such as the other people in the call, together with your microphone, mixed into one recording:

```bash
taskvoice meeting --system-audio -a "Ana,Ben"
```

- It is off unless you pass it, for each meeting. Before recording starts, taskvoice reminds you that the others will be in the recording: tell them, and record only with their consent. See [Other people's voices](privacy.md#other-peoples-voices).
- The recording screen shows where the computer's sound comes from. When none has come for 10 seconds, it says so: macOS gives a program that may not record system audio nothing but silence, which also happens while nobody in the call speaks. The meeting's warnings say so too when no sound came at all.
- **macOS 14.6 or later:** taskvoice records the default output, or the output named in `meeting.system_audio_device`. macOS may ask the first time whether the terminal you run taskvoice in may record system audio; you can change the answer later in System Settings › Privacy & Security › Screen & System Audio Recording. The default output is refused when it has a microphone of its own (a headset, a speakerphone), because that microphone would be recorded instead of what it plays. Set `meeting.system_audio_device` to an output without one, or to a loopback device the call plays to, such as BlackHole: a named device with an input is recorded through that input.
- **Linux:** set `meeting.system_audio_device` to an input that records the output, such as PulseAudio's or PipeWire's `Monitor of ...` source. There is no default.
- The device you record from with `--device` or `audio.device` is never also the computer's side, so your voice is not recorded twice.
- Your microphone sets the pace. When the two devices run at different rates, at slightly different speeds, or one starts late or goes quiet, the computer's side is resampled and fitted to it. If the computer's side stops, the microphone records on alone.

Not yet tried with real devices: the macOS loopback, BlackHole, and Linux monitor sources were not tested on hardware. The mixing is tested with generated sound only.

## Summarize a recording or a transcript

### Start with notes

Use `--transcript` to skip speech-to-text. Replace `NOTES_FILE` with a plain-text transcript or notes file. The following command saves a summary without writing tasks.

```bash
taskvoice meeting --transcript NOTES_FILE --no-tasks
```

taskvoice prints the same summary card as after a [live meeting](#record-a-meeting-live). The saved file can still list proposed actions. Omit `--no-tasks` if you want to review them for Taskwarrior.

For standard input, use `--transcript -` with `--no-tasks`. Piping leaves no terminal for Review. Using `--yes` instead **writes proposed changes automatically**.

### Start with recorded audio

Replace `CALL_AUDIO` with the path to your recording.

```bash
taskvoice meeting --file CALL_AUDIO
```

taskvoice splits WAV files into chunks and checks them against `meeting.max_duration_secs`. The first chunk goes to the server while the rest is still being split. If you cancel, taskvoice still saves every chunk for `meeting reprocess`. Other formats, such as M4A or MP3, go to the server in a single request and must fit its upload limits.

## What the summary contains

The header includes the title, date, meeting ID and available details such as project, duration and attendees. Below it you’ll find a summary, decisions, discussion topics, actions and findings, open questions, timestamped bookmarks and the full transcript. Empty sections are omitted. For a long meeting, taskvoice summarizes sections first and then combines them.

The actions tell what was discussed from what you saved. Until you save tasks, a line says none were saved. Once you do, taskvoice rewrites only that section: each action says which task it became (`saved as task 12`) or `not saved`, and tasks you changed in Review are listed below them. If you renamed or removed that section, taskvoice leaves the file alone and says why. Task numbers are Taskwarrior’s IDs at the time; they change as tasks are completed.

A decision starts with the time in the recording it was made, such as `` `[12:30]` ``, when the transcript marks that time: a recording marks the start and end of each chunk, a transcript file can carry its own `[mm:ss]` or `[h:mm:ss]` marks, and bookmarks count too. taskvoice keeps a time from the LLM only if the transcript or a bookmark shows it, so a decision never points to a time that was guessed. With `--json` the times are in `analysis.decision_times`, in seconds, `null` for a decision without one.

<details>
<summary>Read the sample Markdown, including the transcript</summary>

```markdown
# Draft review

_Date: 2026-12-13 11:13 +01:00 · Project: paper · ID: 20261213-101326-7d59d9_

## Executive Summary

The editor needs a PDF. The figures are ready.

## Key Decisions

- Send the draft as a PDF.

## Discussion Topics

### Submission

- The figures are ready.

## Action Items & Findings

- [ ] Send draft (due:2026-12-14) · saved as task 5

## Open Questions

- Who will check the references?

## Transcript

We reviewed the submission today. The figures are ready. The editor needs a PDF. Send the draft as a PDF tomorrow. Who will check the references?
```

</details>

### Speakers

If your speech-to-text server can tell speakers apart, taskvoice can ask it to. This is off by default. Turn it on for one meeting with `--speakers diarized_json` (OpenAI style: `response_format=diarized_json` and `chunking_strategy=auto`, as `gpt-4o-transcribe-diarize` expects) or `--speakers diarize` (Mistral style: `diarize=true` and segment timestamps), or for every meeting with `meeting.speakers` in your [config](configuration.md). `diarized_json` goes without the vocabulary and attendee hint, because that model refuses one. Speaker segments a server returns without being asked are kept too.

The transcript then has one line per speaker turn, such as `[02:03] Speaker 1: ...`. taskvoice numbers the speakers itself in order of appearance and keeps nothing of the server's own labels. Each chunk (`meeting.chunk_secs`, two minutes by default) is labelled on its own, so the same person can be `Speaker 1` in one chunk and `Speaker 2` in the next. The LLM may name a speaker after one of your `-a` attendees where the transcript shows who it is, for example when someone is addressed by name. taskvoice keeps only names from your attendee list, for labels the chunk has; everyone else stays `Speaker N`. The note lists the names under `## Speakers`, above the transcript. For a long meeting that is summarized in parts, the speakers stay unnamed.

Not yet tried with OpenAI's or Mistral's servers; only against a local test server that answers as their documentation describes.

### Where the file goes

Check these locations in order. The first configured destination wins.

1. `-o PATH` selects a specific file. Replace `PATH` with the destination. **An existing file at that path will be overwritten.**
2. `meetings_dir` in the repository's `.taskvoice.toml`, once you [approve it](projects.md#approve-text-for-your-models) ([Per-repository settings](projects.md#per-repository-settings)).
3. `meeting.dir` in your config file.
4. The `meetings` folder in the taskvoice state directory ([Privacy and your data](privacy.md) says where that is).

Without `-o`, files are named after the date and title, for example `2026-12-10_weekly-sync.md`. taskvoice adds a number if the name is already taken.

Before reusing or deleting a saved note, taskvoice checks the meeting ID in its header and refuses symbolic links. A repository-configured note must still be inside its original repository. If you have replaced the file or changed the header, use `meeting reprocess MEETING_ID -o NEW_PATH` to choose another file. You can delete the session and leave the file alone by omitting `--delete-markdown`.

## Tasks from a meeting

- The LLM proposes new tasks, findings and changes to open tasks, for example completing a task the meeting reports as done. They go through the same Review screen as a capture.
- Each new task and finding is annotated `meeting: TITLE (FILE)`, so you can find the summary it came from. Meetings never attach the transcript to tasks.
- `--log-summary` also proposes a one-line summary as a finding tagged `meeting`. If the LLM is unavailable, the transcript and a warning are saved. The warning never becomes a finding. Reprocess the meeting once the LLM is working again.
- [Preview undo](undo-and-retry.md#preview-and-undo) with `taskvoice undo --dry-run` before reversing any changes. Check the receipt for changes that cannot be undone.
- If Taskwarrior could not supply all the workspace data, the note warns you. Check the proposed items against your tasks before accepting them.

### When writing tasks fails

The summary stays saved. Choose the recovery step that matches the reported outcome.

| Outcome | What to do |
| --- | --- |
| The first write failed before any tasks changed | Run `taskvoice meeting reprocess MEETING_ID` to propose the tasks again. |
| Some tasks were committed | Check `taskvoice retry --list`. Use [retry](undo-and-retry.md) to commit the saved remainder. If saving the remainder failed, compare the summary with Taskwarrior before adding anything manually. |
| A write may have reached Taskwarrior | Check Taskwarrior first. Automatic recommit is disabled. A retry may still contain items that were never attempted. |
| taskvoice reports a busy meeting | Wait for the active recording, reprocess, retry or deletion to finish, then check `meeting show` before trying again. |

Resolve a saved remainder before deleting the meeting or using `--recommit`. Use `taskvoice retry NAME --drop` only if you want to discard that remainder. `NAME` comes from `taskvoice retry --list`.

## Manage saved meetings

1. List meetings for this project.

   ```bash
   taskvoice meeting list
   ```

   `list` (alias `ls`) shows each meeting’s ID, date, duration, title, status and proposed item count. Use `-n 5` for the latest five. `--all` covers every project, as does running outside Git. The list reads each meeting’s small `meta.json`, not its transcript. A meeting that cannot be read is named under the list instead of being left out silently; move its folder out of `meeting_sessions` in the [state directory](privacy.md#what-is-stored-on-your-machine) once you have looked at it.

2. Open the latest summary.

   ```bash
   taskvoice meeting show latest
   ```

   Use `--raw` for plain Markdown or `--transcript` to include the transcript. **JSON output always includes the full transcript.**

3. Optional: replace `latest` with an ID from the list. A unique prefix such as `20261213-1013` also works. `show` and `reprocess` default to `latest`.

Put options after the subcommand, as in `taskvoice meeting list --all`. Recording options such as `--file` belong to `meeting` itself.

### Reprocess a saved meeting

`reprocess` retries missing transcriptions and rewrites the summary file. Save any manual edits elsewhere first, or [rewrite one section](#rewrite-one-section-and-keep-your-edits) instead. Replace `MEETING_ID` with the ID from the list.

```bash
taskvoice meeting reprocess MEETING_ID -i "focus on action items"
```

- After task creation, reprocessing skips further task writes even if Taskwarrior returned no UUID. **`--recommit` can create duplicates.** Check [the previous outcome](#when-writing-tasks-fails) before using it.
- Reprocessing normally keeps the original project, including a global meeting.
- A title you gave with `--title` stays. Pass `--title` again to change it, or `--title ""` to let the LLM choose one.
- If the repository's `meetings_dir` is not [approved](projects.md#approve-text-for-your-models) any more, the note goes where a new meeting's would and a warning names the folder. The earlier note stays in the repository as it was.
- If the LLM fails while reprocessing a meeting that already has a summary, taskvoice keeps the existing summary and file. `-i` adds [instructions](configuration.md#custom-instructions) for the summary.

### Rewrite one section and keep your edits

`--section` asks the LLM again for one section (`summary`, `decisions`, `topics`, `actions` or `questions`) and replaces only that section of the note. Everything else in the file, including your own edits and sections you added, stays byte for byte. A section that is now empty is removed. It writes no tasks.

```bash
taskvoice meeting reprocess MEETING_ID --section decisions
```

taskvoice refuses, before it asks the LLM, when the section is no longer clear: the header no longer names the meeting, the heading appears twice, or a section that had content has lost its heading. It also refuses while audio is untranscribed, before the meeting has a summary, and with `-p` or `--no-project`, because those would change the other sections or the header. A note in a repository whose `meetings_dir` is no longer approved is refused too. If the LLM fails, nothing changes. The JSON output adds `section`.

### Share a meeting

`share` prints a copy of the note that you can pass on. It leaves out the transcript, the bookmarks with the notes you typed, the meeting ID, warnings and task numbers ("saved as a task", "Done: ..." instead of "Done #12: ..."), and shows your home folder as `~` wherever a path mentions it. `--transcript` and `--bookmarks` put those parts back. Nothing is sent anywhere: the copy goes to stdout or to a local file.

```bash
taskvoice meeting share MEETING_ID
taskvoice meeting share MEETING_ID -o weekly-sync-shared.md
```

With `-o`, taskvoice first shows the exact text it will write and asks before writing; without a terminal, pass `--yes`. It never replaces the meeting's own note or another file that starts with a meeting's header. Read the copy before you send it: summaries and actions can still quote what was said, and paths outside your home folder stay as they are.

### Change a meeting’s project

1. Check `taskvoice meeting list --all` and copy the full `MEETING_ID`. With all projects in view, `latest` could select a different meeting.
2. Replace `PROJECT` with the destination name. Keep `--all` so taskvoice can find the meeting in its old project. This command rewrites the summary and skips task creation.

   ```bash
   taskvoice meeting reprocess MEETING_ID --all -p PROJECT --no-tasks
   ```

To remove the project instead, replace `--all -p PROJECT` with `--no-project`. This also searches across projects. Tasks already in Taskwarrior keep their projects.

### Delete a meeting

**Deletion cannot be undone.** Check the ID with `taskvoice meeting show MEETING_ID`. To remove the saved session, transcript and audio, use `taskvoice meeting delete MEETING_ID` and confirm. The Markdown file stays unless you add `--delete-markdown`. The alias is `rm`. Without a terminal, deletion requires `--yes`.

## Resume after a cancel

If you press <kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> while a meeting is being transcribed or summarized, the meeting is kept and taskvoice prints its ID. Replace `MEETING_ID` with that ID to finish later.

```bash
taskvoice meeting reprocess MEETING_ID
```

## From scripts

`meeting` checks for a terminal after saving its summary. Without a terminal, or with `--json`, it exits with code 1 if proposals still need Review. A meeting without proposals can succeed. Use `--no-tasks` for notes alone, or `--yes` to apply changes without review.

With `--yes`, a meeting whose summary fails exits with code 1 after saving its transcript and note, and the error names `taskvoice meeting reprocess ID`. Add `--allow-fallback` to accept the note without a summary and exit with code 0.

For `meeting --json` and `meeting reprocess --json`, check `meeting.status`, `meeting.progress` and `committed_batch`. A successful command can return `committed_batch: null` when it made no task changes. See [Scripting](scripting.md#json-output).

With `meeting show --json`, check the chunk entries and `progress` alongside `status`. A partial transcript can have a successful summary. `progress.commit_pending` means a Taskwarrior write is in progress or still unconfirmed. `progress.pending_retry` means some tasks are awaiting retry.

## More options

`meeting` also takes `--device` (another microphone), `--system-audio`, `--chunk-secs`, `--no-live-transcribe`, `--keep-audio`, `--speakers` and `-o`. `reprocess` accepts `--title`, `-a`, `-o`, `--no-tasks`, `--log-summary` and `--section` to change a saved meeting. Run `taskvoice meeting --help` or, for a specific action, a command such as `taskvoice meeting reprocess --help`.

Next: [Daily commands](daily-use.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [How taskvoice picks a project](projects.md)
