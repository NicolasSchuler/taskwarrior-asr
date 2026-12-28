# Roadmap: ideas not built yet

This page is for users who want to know what taskvoice does not do yet, and for contributors looking for work. Nothing here works today. Command names and keys are illustrative. The [guides](README.md#everyday-use) describe what works.

Where part of an idea exists, the entry says what and links to it.

| Idea | What you would gain |
| --- | --- |
| [Work from the daily list](#work-from-the-daily-list) | Find, inspect and reschedule tasks in one place. |
| [Undo a selected change](#undo-a-selected-change) | Reverse one mistake while protecting later edits. |
| [Correct a proposal by voice](#correct-a-proposal-by-voice) | Fix a detail without repeating the capture. |
| [Show what blocks a task](#show-what-blocks-a-task) | See which work can start and what it unlocks. |
| [Prepare the next meeting](#prepare-the-next-meeting) | Carry forward unfinished work and open questions. |
| [Focus on a Git branch](#focus-on-a-git-branch) | Recover the context of a particular change. |
| [Capture recurring tasks](#capture-recurring-tasks) | Set up a repeated commitment once. |
| [Compare experiments](#compare-experiments) | See what changed between runs and what happened. |
| [Check what the microphone heard](#check-what-the-microphone-heard) | Catch poor audio while you can still fix it. |
| [Find work that fits your time](#find-work-that-fits-your-time) | Use a short gap between commitments. |
| [Review a capture hands-free](#review-a-capture-hands-free) | Approve a capture away from the keyboard. |
| [Capture on a phone](#capture-on-a-phone) | Record an idea on the go and review it at your desk. |
| [Say a pause note](#say-a-pause-note) | Leave a note on where you stopped without typing. |
| [Rebind interactive keys](#rebind-interactive-keys) | Adapt Review, Today and Triage to non-QWERTY layouts or accessibility needs. |

## Work from the daily list

In [`today`](daily-use.md#plan-your-day), pressing <kbd>/</kbd> would filter the list as you type. A key would set a deadline or hide a task until a date you choose. Filters would show waiting tasks or only the work due today, and the screen would show the active filter and how to clear it.

Exists: <kbd>Enter</kbd> shows a task's notes, tags and dates, and the selection stays on the task you were reading when the list is reordered ([Today keys](keys.md#today)).

## Undo a selected change

You moved a deadline in the wrong project, then added two useful findings elsewhere. A history view would let you find the change by project, time or source and undo only the deadline. The findings and any later tag changes would stay. If someone changed the deadline again since, the preview would show both dates and leave the conflict to you.

Exists: `taskvoice undo` reverts the newest change first, and `--skip-conflicts` reverts what it still can ([Undo](undo-and-retry.md#preview-and-undo)).

## Correct a proposal by voice

With a card selected in [Review](capture.md#the-review-screen), you could say “Make that next Friday and give it high priority.” Only that card would change, with the changed fields highlighted. You could also correct a misheard transcript and have the proposals made again, with the previous draft available to restore. Saving would still need the usual confirmation.

## Show what blocks a task

“Once the baseline finishes, update the table, then send the draft.” Review would show the tasks in order, with each prerequisite named, and save them as Taskwarrior dependencies. In `today`, “Update the table” would carry the label **Blocked by ‘Run the baseline’**, and finishing the baseline would make the next task available. Selecting the blocker would take you to it. You would not need Taskwarrior's dependency syntax.

## Prepare the next meeting

Before a weekly sync, you could select the previous [meeting](meetings.md) and draft an agenda. It would group outstanding commitments by owner, show what was completed and bring forward unanswered questions. Each entry would link to its task or the earlier discussion. Removing a resolved question would change only the draft.

## Focus on a Git branch

A **Current branch** filter would bring together findings recorded on a branch and tasks you explicitly linked to it. The branch name and a **Show whole project** action would stay visible, so shared project work stays easy to find.

Exists: `taskvoice findings --branch` lists the findings logged on a branch ([Search findings](daily-use.md#search-findings)).

## Capture recurring tasks

“Every Monday, review open pull requests.” Review would show the repeat rule in plain words and preview the next dates, so you could correct the weekday before saving the series. When rescheduling, you would choose **This occurrence** or **Future occurrences**, and the preview would show which dates move.

## Compare experiments

“At learning rate 0.001, accuracy reached 87.3 percent. Try 0.0005 next.” Review would propose a finding with the parameter, the measurement and the Git revision, plus a separate follow-up task. An experiment view would line up comparable runs and flag missing values or different test conditions. Opening a row would show the original finding.

## Check what the microphone heard

A short playback would let you hear a recording before it is sent. An optional spoken test in `doctor` would show how your speech server transcribes a sentence you know.

Exists: the recording screen warns about a quiet microphone, turns red when the input comes close to clipping and, with `audio.stop_after_silence_secs` set, shows when it will stop ([Capture from the microphone](capture.md#capture-from-the-microphone)).

## Find work that fits your time

You could add “about 15 minutes” when capturing a task, then ask “What fits before my meeting in 20 minutes?” taskvoice would show open tasks within that budget, with your estimates beside them. Tasks without an estimate would be listed separately, so you would not need to estimate your whole backlog. `today` would offer the same filter.

## Review a capture hands-free

In an optional spoken Review, taskvoice would read each proposal aloud, including its project and deadline. You could say “keep,” “skip,” “repeat” or “change the date.” A final readback would summarize the selected changes and wait for an explicit “save.” Silence would save nothing.

## Capture on a phone

A phone companion would record a thought offline, keep the time it was recorded and an optional project, and show **Saved on phone**, **Transferred** or **Ready for review**. The computer would transcribe it with your servers and put the result in the inbox.

Exists: record with any app into a synced folder and run `taskvoice import FOLDER`, which queues each new recording in the [inbox](capture.md#review-captures-later-the-inbox) ([Import recordings from a synced folder](integrations.md#import-recordings-from-a-synced-folder)).

## Say a pause note

`taskvoice pause` would accept the note as speech, like a capture.

Exists: [`pause` and `resume`](daily-use.md#pause-and-resume-a-project) with a typed note or one on standard input.

## Rebind interactive keys

A minimal `[keys]` section in `config.toml` would let you remap navigation and action keys in Review, Today and Triage for non-QWERTY layouts, Vim/Emacs muscle memory or accessibility tools, with the key bar and `?` help overlay showing your active bindings automatically.

Exists: `--plain` and `ui.plain = true` replace full-screen key bindings with line-oriented prompts ([Plain mode](keys.md#plain-mode)).

## Measured and left out

These three changes were measured while improving speed and left out. They are listed so nobody repeats the work without new evidence.

- **Transcribing while you speak.** A long dictation would go to the speech server in parts while you still speak, so the wait after you stop would not grow with its length. [Meetings](meetings.md) already work this way; captures send the whole recording after you stop.
- **A cache for `status --oneline`.** A copy of the open tasks, keyed by the size and time of Taskwarrior's files, would let the shell hook skip Taskwarrior. With `--cooldown`, as the [shell hook](integrations.md#shell-aliases-and-the-repository-hook) runs it, a repeat in the same folder already starts no process, so the cache would save only the first call in each window. It would also have to follow Taskwarrior 3's write-ahead log and Taskwarrior 2's separate files. The numbers are in [Performance measurements](../docs/contributing/performance-and-test-plan.md#writes-git-and-the-shell-hook).
- **Downsampling while recording.** A recording would be kept at 16 kHz while it is made instead of at the microphone's own rate, which would use less memory and skip a conversion when you stop. `audio.max_duration_secs` already caps a recording's length and so its memory.

## How to check ease of use

Ask someone new to taskvoice to try these scenarios without telling them which keys or commands to use. Watch where they hesitate, and ask what they expect to happen before they confirm.

| Scenario | What would show that the design works |
| --- | --- |
| Skip a personal reminder, then correct a work deadline in Review. | The user can predict the saved task and its note. The personal reminder appears in neither. |
| Try to complete “Send invoice” when the only task is “Send manuscript.” | The user spots the mismatch and leaves the manuscript task open. |
| Capture a task with the hotkey while busy. | The user can tell what is saved and what waits in the inbox, and can find both later. |
| Open Monday’s “tomorrow” capture from the inbox on Wednesday. | The user recognizes Tuesday as the intended deadline and can decide whether to move it. |
| Undo a deadline change after adding a tag. | The user can identify the field being restored and verify that the tag survives. |
| Check why a team made a decision. | The user can reach the original passage and tell whether it supports the answer. |

Next: [Capture and review](capture.md) · [Tasks and findings](daily-use.md) · [Contributing](../CONTRIBUTING.md)
