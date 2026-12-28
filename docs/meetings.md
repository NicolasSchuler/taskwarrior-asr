# Record and summarize meetings

Turn a meeting into a Markdown note with a summary, and decide which of its tasks go to Taskwarrior.

[Record live](#record-a-meeting-live) · [Use a file](#summarize-a-recording-or-a-transcript) · [Review tasks](#tasks-from-a-meeting) · [Find a meeting](#manage-saved-meetings) · [Recover](#when-writing-tasks-fails)

> **Before recording**, make sure participants agree to recording and processing. By default, audio goes to your speech server in parts while you talk. The language model receives the transcript. The meeting note includes the full transcript, even with `--no-tasks` or if you save no tasks. [Check what leaves your machine](privacy.md#what-leaves-your-machine) and [where the file goes](#where-the-file-goes).

A meeting uses the [project](projects.md#how-the-project-is-chosen) you start it in. `meet` is a short alias for `meeting`.

## Record a meeting live

1. Change into the repository the meeting belongs to.
2. Start recording. You can omit the title and attendees.

   ```bash
   taskvoice meeting --title "Weekly sync" -a "Ana,Ben"
   ```

   - Without `--title`, the language model writes one.
   - The names of the people taking part help to spell them and to give each task its owner.
3. Optional: press <kbd>m</kbd> to bookmark the current moment.
4. Optional: press <kbd>b</kbd> to bookmark it with a note. Type the note, then press <kbd>Enter</kbd> to save it or <kbd>Esc</kbd> to drop it.
5. Optional: press <kbd>Space</kbd> to pause, and again to resume.
6. Press <kbd>Enter</kbd> to finish. taskvoice transcribes what is left, writes the summary, saves the note as a Markdown file and shows the summary.
7. Check the proposed tasks on the [Review screen](capture.md#the-review-screen), then press <kbd>Enter</kbd> to save them. To save none, press <kbd>Esc</kbd> and then <kbd>y</kbd>. The meeting note stays either way.

![The meeting screen for Weekly paper sync in the paper project at 23 minutes 57 seconds: moving bars for the sound level, the time, one bookmark and the last words heard. Pressing m shows Bookmarked 24:02. After Enter, taskvoice transcribes the last part and summarizes 3660 words; both screens say that Esc stops and what is kept. The summary card shows the title, the decisions, the open question and where the note is saved.](assets/meeting.gif)

This recording is simulated: taskvoice's own screens, drawn with made-up sound, words and summary instead of a microphone and servers, and a shortened note path. It shows the last seconds of a meeting. <kbd>m</kbd> adds a bookmark, and after <kbd>Enter</kbd> the summary lists the decisions, with the time each was made where the transcript shows it, and the open questions. Review of the proposed tasks follows.

The screen shows the time, how loud the sound is and the last words heard. It says more only when something differs, for example when transcribing falls behind (it catches up later) or a microphone stays silent.

<kbd>Esc</kbd> during the recording discards it. A longer recording [asks first](keys.md#discarding). Parts already sent have reached the server.

### Live transcription and chunks

<details>
<summary>How audio is transcribed, kept and recovered</summary>

- The recording is split into chunks of about `meeting.chunk_secs` each, or shorter ones when those would need too much memory.
- If your disk is too slow to keep up, the recording stops early, and taskvoice saves what it has and warns you. Check that the summary covers the end of the meeting.
- While `meeting.live_transcribe` is on (the default), each finished chunk is transcribed in the background as you talk, so little is left to do when you finish.
- Each chunk goes to the server with your vocabulary, the attendees and the end of the chunk before it, so a sentence cut at the boundary and names said earlier carry over. While you record, chunks go one after the other. What is left when you finish, a `--file` and a reprocess go out up to `meeting.asr_concurrency` at a time (default 2). Set `meeting.asr_concurrency = 1` if your server cannot hold two requests at once. `asr.command` always runs one chunk at a time.
- taskvoice removes chunk audio after saving a complete transcript unless you set `meeting.keep_audio` or `--keep-audio`. If that fails, taskvoice warns you.
- If transcribing fails or all the audio is silent, the audio stays on disk, and `meeting reprocess` transcribes it again.
- A live recording stops by itself at `meeting.max_duration_secs` (default 14400, four hours; `0` means no limit). WAV files passed with `--file` are checked against the same limit.

`taskvoice config example` prints the defaults. [Configuration](configuration.md) explains how to change them.

</details>

### Record what the computer plays

For a call on this computer, `--system-audio` records what the computer plays, such as the other people in the call, together with your microphone, mixed into one recording:

```bash
taskvoice meeting --system-audio -a "Ana,Ben"
```

- It is off unless you pass it, for each meeting. Before recording starts, taskvoice reminds you to tell the others: record only with their consent. See [Other people's voices](privacy.md#other-peoples-voices).
- The recording screen shows where the computer's sound comes from. When none comes for a while, it says so. Nobody may be speaking, or macOS does not let your terminal record system audio: a program without that permission gets only silence.
- **macOS 14.6 or later:** taskvoice records the default output, or the output named in `meeting.system_audio_device`. macOS may ask the first time whether the terminal you run taskvoice in may record system audio; you can change the answer later in System Settings › Privacy & Security › Screen & System Audio Recording. The default output is refused when it has a microphone of its own (a headset, a speakerphone), because that microphone would be recorded instead of what it plays. Set `meeting.system_audio_device` to an output without one, or to a loopback device the call plays to, such as BlackHole: a named device with an input is recorded through that input.
- **Linux:** set `meeting.system_audio_device` to an input that records the output, such as PulseAudio's or PipeWire's `Monitor of ...` source (taskvoice lists PulseAudio/PipeWire sources natively and falls back to ALSA when none is running). There is no default.
- The device you record from with `--device` or `audio.device` is never also the computer's side, so your voice is not recorded twice.
- Your microphone sets the pace. When the two devices run at different rates, at slightly different speeds, or one starts late or goes quiet, the computer's side is resampled and fitted to it. If the computer's side stops, the microphone records on alone.

Not yet tried with real devices: the macOS loopback, BlackHole, and Linux monitor sources were not tested on hardware. The mixing is tested with generated sound only.

## Summarize a recording or a transcript

### Start with notes

Use `--transcript` when you have the words already. Replace `NOTES_FILE` with a plain-text transcript or notes file. This command saves a note and proposes no tasks.

```bash
taskvoice meeting --transcript NOTES_FILE --no-tasks
```

taskvoice prints the same summary as after a [live meeting](#record-a-meeting-live). The note can still list tasks. Leave out `--no-tasks` to review them for Taskwarrior.

For standard input, use `--transcript -` with `--no-tasks`. Piping leaves no terminal for Review. Using `--yes` instead **saves the proposed tasks without Review**.

### Start with recorded audio

Replace `CALL_AUDIO` with the path to your recording.

```bash
taskvoice meeting --file CALL_AUDIO
```

taskvoice splits WAV files into parts and checks them against `meeting.max_duration_secs`. If you stop it, the recording is kept for `meeting reprocess`. Other formats, such as M4A or MP3, go to the server in a single request and must fit its upload limits.

## What the summary contains

The meeting note starts with the title, date, meeting ID and details such as project, duration and attendees. Below are a summary, decisions, discussion topics, tasks and findings, open questions, your bookmarks and the full transcript. Empty sections are left out. For a long meeting, taskvoice summarizes parts first and then combines them.

The tasks section tells what was discussed from what you saved. Until you save tasks, a line says that none were saved. Once you do, each task says `saved as task 12` or `not saved`, a finding says `saved as a finding`, and changes to other tasks are listed below. taskvoice rewrites only that section. If you renamed or removed it, taskvoice leaves the file alone and says why. Task numbers are Taskwarrior’s numbers at the time; they change as tasks are completed.

A decision starts with the time in the recording it was made, such as `` `[12:30]` ``, when the transcript or a bookmark shows that time. A transcript file can carry its own `[mm:ss]` or `[h:mm:ss]` marks. With `--json` the times are in `analysis.decision_times`, in seconds, `null` for a decision without one.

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

If your speech server can tell speakers apart, taskvoice can ask it to. This is off by default. Turn it on for one meeting with `--speakers diarized_json` (OpenAI style: `response_format=diarized_json` and `chunking_strategy=auto`, as `gpt-4o-transcribe-diarize` expects) or `--speakers diarize` (Mistral style: `diarize=true` and segment timestamps), or for every meeting with `meeting.speakers` in your [config](configuration.md); `meeting reprocess --speakers` overrides it when re-transcribing saved audio. `diarized_json` goes without the vocabulary and attendee hint, and `diarize` omits both the language and vocabulary hints, because those models refuse them. Speaker segments a server returns without being asked are kept too.

The transcript then has one line per speaker turn, such as `[02:03] Speaker 1: ...`. taskvoice numbers the speakers itself in order of appearance and keeps nothing of the server's own labels. Each chunk (`meeting.chunk_secs`, two minutes by default) is labelled on its own, so the same person can be `Speaker 1` in one chunk and `Speaker 2` in the next. The language model may name a speaker after one of your `-a` attendees where the transcript shows who it is, for example when someone is addressed by name; everyone else stays `Speaker N`. The note lists the names under `## Speakers`, above the transcript. For a long meeting that is summarized in parts, the speakers stay unnamed.

Not yet tried with OpenAI's or Mistral's servers; only against a local test server that answers as their documentation describes.

### Where the file goes

Check these locations in order. The first configured destination wins.

1. `-o PATH` selects a specific file. Replace `PATH` with the destination. **An existing file at that path will be overwritten.**
2. `meetings_dir` in the repository's `.taskvoice.toml`, once you [approve it](projects.md#approve-text-for-your-models) ([Per-repository settings](projects.md#per-repository-settings)).
3. `meeting.dir` in your config file.
4. The `meetings` folder in the taskvoice state directory ([Privacy and your data](privacy.md) says where that is).

Without `-o`, files are named after the date and title, for example `2026-12-10_weekly-sync.md`. taskvoice adds a number if the name is already taken.

taskvoice rewrites or deletes a note only if its header still names the meeting, and never through a symbolic link. If you have replaced the file or changed the header, use `meeting reprocess MEETING_ID -o NEW_PATH` to choose another file (`MEETING_ID` is the ID printed on the note and in [`taskvoice meeting list`](#manage-saved-meetings)).

## Tasks from a meeting

- The language model proposes new tasks, findings and changes to open tasks, for example marking a task done that the meeting reports as finished. They go through the same Review screen as a capture.
- Leaving Review asks "Save no tasks? The meeting note stays." To review the tasks again later, [reprocess the meeting](#reprocess-a-saved-meeting); taskvoice names the command as you leave.
- Each new task and finding gets a note `meeting: TITLE (FILE)`, so you can find the meeting it came from. The transcript is never attached to tasks.
- `--log-summary` also proposes a one-line summary as a finding tagged `meeting`.
- If the language model fails, the note holds the transcript and a warning. Reprocess the meeting once the model works again.
- To take the tasks back, [preview undo](undo-and-retry.md#preview-and-undo) first.
- If taskvoice could not read all your tasks, the note warns you. Compare the proposed items with your tasks before you save them.

### Leave out other people's tasks

The summary puts a name before a task that was given to someone, such as `[Ben] Ask the program chairs`. Tell taskvoice who you are, and tasks for other people start as skipped in Review:

```bash
taskvoice config set meeting.my_name Ana
```

Press <kbd>Space</kbd> to bring one back. With `--yes` they are left out, and taskvoice names them. Tasks for everyone, for nobody in particular or for an unnamed speaker stay. The note always lists all of them.

### When writing tasks fails

The meeting note stays saved. Choose the step that matches what taskvoice reported.

| Outcome | What to do |
| --- | --- |
| Nothing was saved to Taskwarrior | Run `taskvoice meeting reprocess MEETING_ID` to propose the tasks again |
| Some tasks were saved | Open the rest from [the inbox](capture.md#review-captures-later-the-inbox): `taskvoice inbox --list` shows it. If the rest could not be kept, compare the note with Taskwarrior and add what is missing |
| A save may have reached Taskwarrior | [Check Taskwarrior first](undo-and-retry.md#if-a-write-might-have-succeeded). taskvoice does not save these tasks again by itself |
| The meeting is busy | Wait until the other taskvoice has finished with it, then try again |

Save or discard what waits in the inbox before you delete the meeting or use `--recommit`.

## Manage saved meetings

1. List meetings for this project.

   ```bash
   taskvoice meeting list
   ```

   `list` (alias `ls`) shows each meeting’s ID, date, duration, title and status, and how many items were proposed and saved. Use `-n 5` for the latest five. `--all` covers every project, as does running outside Git. A meeting that cannot be read is named under the list; once you have looked at it, move its folder out of `meeting_sessions` in the [state directory](privacy.md#what-is-stored-on-your-machine).

2. Show the latest one.

   ```bash
   taskvoice meeting show latest
   ```

   It is laid out for reading on a terminal. In a pipe or with `--raw` you get the Markdown. `--transcript` adds the transcript. **JSON output always includes the full transcript.**

3. Optional: replace `latest` with an ID from the list. A unique prefix such as `20261213-1013` also works. `show` and `reprocess` default to `latest`.

Put options after the subcommand, as in `taskvoice meeting list --all`. Recording options such as `--file` belong to `meeting` itself.

### Reprocess a saved meeting

`reprocess` transcribes what is missing, summarizes the meeting again and rewrites the note. Save any manual edits elsewhere first, or [rewrite one section](#rewrite-one-section-and-keep-your-edits) instead. Replace `MEETING_ID` with the ID from the list.

```bash
taskvoice meeting reprocess MEETING_ID -i "focus on action items"
```

- Once tasks from a meeting were saved, reprocessing proposes none again. `--recommit` does, and **can create duplicates**: check [what was saved](#when-writing-tasks-fails) first.
- The meeting keeps its project, or none.
- A title you gave with `--title` stays. Pass `--title` again to change it, or `--title ""` to let the language model write one.
- If you have taken back your [approval](projects.md#approve-text-for-your-models) of the repository's `meetings_dir`, the note goes where a new meeting's would and a warning names the folder. The earlier note stays in the repository as it was.
- If the language model fails, taskvoice keeps the existing summary and note.
- `-i` adds [instructions](configuration.md#custom-instructions) for the summary.

### Rewrite one section and keep your edits

`--section` asks the language model again for one section (`summary`, `decisions`, `topics`, `actions` or `questions`) and replaces only that section of the note. Everything else in the file, including your own edits and sections you added, stays as it is. A section that comes back empty is removed. No tasks are proposed.

```bash
taskvoice meeting reprocess MEETING_ID --section decisions
```

taskvoice refuses when it cannot tell which part to replace: the header does not name the meeting, the heading appears twice, or a section that had content has lost its heading. It also refuses while audio is not transcribed yet, before the meeting has a summary, with `-p` or `--no-project`, and for a note in a repository whose `meetings_dir` is not approved. If the language model fails, nothing changes.

### Share a meeting

`share` prints a copy of the note that you can pass on. It leaves out the transcript, your bookmarks and their notes, the meeting ID and warnings. `--transcript` and `--bookmarks` put those parts back. The copy never says which tasks you saved, names no task numbers and shows your home folder as `~`. Nothing is sent anywhere: the copy goes to stdout or to a local file.

```bash
taskvoice meeting share MEETING_ID
taskvoice meeting share MEETING_ID -o weekly-sync-shared.md
```

With `-o`, taskvoice shows the exact text and asks before writing it; without a terminal, pass `--yes`. It never replaces the meeting's own note or another file that starts with a meeting's header. Read the copy before you send it: the summary and the tasks can still quote what was said, and paths outside your home folder stay as they are.

### Change a meeting’s project

1. Check `taskvoice meeting list --all` and copy the full `MEETING_ID`. With all projects in view, `latest` could select a different meeting.
2. Replace `PROJECT` with the destination name. Keep `--all` so taskvoice can find the meeting in its old project. This command rewrites the note and proposes no tasks.

   ```bash
   taskvoice meeting reprocess MEETING_ID --all -p PROJECT --no-tasks
   ```

To remove the project instead, replace `--all -p PROJECT` with `--no-project`. This also searches across projects. Tasks already in Taskwarrior keep their projects.

### Delete a meeting

**Deletion cannot be undone.** Check the ID with `taskvoice meeting show MEETING_ID`. To remove the saved transcript and audio, use `taskvoice meeting delete MEETING_ID` and confirm. The Markdown note stays unless you add `--delete-markdown`. The alias is `rm`. Without a terminal, deletion requires `--yes`.

## Stop and go on later

While a meeting is transcribed or summarized, <kbd>Esc</kbd> stops the work and keeps the recording or the transcript. taskvoice prints the command that goes on, with the meeting's ID.

```bash
taskvoice meeting reprocess MEETING_ID
```

## From scripts

`meeting` saves its note first. Without a terminal, or with `--json`, it then exits with code 1 if it proposed tasks, since nobody can review them. Use `--no-tasks` for the note alone, or `--yes` to save the tasks without Review.

With `--yes`, a meeting whose summary fails exits with code 1 after saving its transcript and note, and the error names the command that goes on. Add `--allow-fallback` to accept the note without a summary and exit with code 0.

For `meeting --json` and `meeting reprocess --json`, check `meeting.status`, `meeting.progress` and `committed_batch`. A successful command can return `committed_batch: null` when it made no task changes. See [Scripting](scripting.md#json-output).

With `meeting show --json`, check the chunk entries and `progress` alongside `status`. A partial transcript can have a successful summary. `progress.commit_pending` means that tasks are being saved, or that a save is still unconfirmed. `progress.pending_retry` means that some tasks wait in the inbox.

## More options

`taskvoice meeting --help` lists every option, the rare ones under "Advanced". For what you can do with a saved meeting, run a command such as `taskvoice meeting reprocess --help`.

Next: [Daily commands](daily-use.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [How taskvoice picks a project](projects.md)
