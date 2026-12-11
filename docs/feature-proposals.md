# Proposed improvements to taskvoice

For taskvoice users and contributors, this page shows how the proposed features would work, what you would gain and what should make each one easy to learn.

**Start with Review.** If you dictate three things, skip one and correct a deadline on another, you should be able to see exactly what will be saved. Improving that one screen helps with voice captures, typed text, meetings and retries.

The interactions below are design proposals. Command names and controls are illustrative. The [user guides](README.md#everyday-use) describe what works today.

## Suggested priorities

The ranking weighs how often a feature could help, the cost of a mistake and the effort to build it. The links lead to examples grouped by workflow.

Each design aims to make the next action easy to find, show what will happen before you commit and give you a way to correct mistakes. The [usability scenarios](#how-to-check-ease-of-use) suggest how to test those expectations.

| Rank | Proposal | What you gain |
| --- | --- | --- |
| 1 | [Edit Review cards in place](#edit-review-cards-in-place) | Fix one field without losing other choices. |
| 2 | [Confirm weak matches](#confirm-weak-matches) | Avoid closing the wrong task. |
| 3 | [Review hotkey captures later](#review-hotkey-captures-later) | Capture a thought without interrupting your work. |
| 4 | [Retry without starting over](#retry-without-starting-over) | Keep corrected text, deadlines and scope after a failure. |
| 5 | [Add details to a matching task](#add-details-to-a-matching-task) | Keep new information without creating duplicates. |
| 6 | [Pause and resume project work](#pause-and-resume-project-work) | Pick up where you left off after switching projects. |
| 7 | [Work from the daily list](#work-from-the-daily-list) | Find, inspect and reschedule tasks in one place. |
| 8 | [Undo a selected change](#undo-a-selected-change) | Reverse one mistake while protecting later edits. |
| 9 | [Search findings by exact terms](#search-findings-by-exact-terms) | Retrieve short names, flags and measurements. |
| 10 | [Check the sources behind an answer](#check-the-sources-behind-an-answer) | Verify a decision against the original evidence. |
| 11 | [Remember corrected spellings](#remember-corrected-spellings) | Spend less time fixing recurring transcription errors. |
| 12 | [Review meeting notes before sharing](#review-meeting-notes-before-sharing) | Share accurate commitments and keep the transcript private. |
| 13 | [Correct a proposal by voice](#correct-a-proposal-by-voice) | Fix a detail without repeating the capture. |
| 14 | [Show what blocks a task](#show-what-blocks-a-task) | See which work can start and what it unlocks. |
| 15 | [Prepare the next meeting](#prepare-the-next-meeting) | Carry forward unfinished work and open questions. |
| 16 | [Choose what a coding agent can do](#choose-what-a-coding-agent-can-do) | Control which projects and details an agent can access. |
| 17 | [Focus on a Git branch](#focus-on-a-git-branch) | Recover the context of a particular change. |
| 18 | [Capture recurring tasks](#capture-recurring-tasks) | Set up a repeated commitment once. |
| 19 | [Compare experiments](#compare-experiments) | See what changed between runs and what happened. |
| 20 | [Check what the microphone heard](#check-what-the-microphone-heard) | Catch poor audio while you can still fix it. |
| 21 | [Find work that fits your time](#find-work-that-fits-your-time) | Use a short gap between commitments. |
| 22 | [Review a capture hands-free](#review-a-capture-hands-free) | Approve a capture away from the keyboard. |
| 23 | [Capture on a phone](#capture-on-a-phone) | Record an idea on the go and review it at your desk. |

## Capture and review

### Edit Review cards in place

You say “Send the plots on Friday and pick up a birthday present.” You skip the personal task, then realize the plots are due Thursday. Selecting the due date on the [Review card](capture.md#the-review-screen) would let you change it in place. The card would show **Friday → Thursday** and leave the personal task skipped.

The selected card would show keys for changing its text, dates, project and tags. You could expand the transcript, undo the last edit or open the full editor. Returning from the editor would preserve skips on unchanged cards.

After a skip, Review would omit the full transcript from the remaining tasks by default, so the birthday reminder stays out of the work project. A final preview would show the selected items and any text attached to them.

### Confirm weak matches

Suppose you type `taskvoice done send invoice` and the only candidate is “Send manuscript.” Today, the shared word “send” can be enough to [complete that task immediately](daily-use.md#complete-a-task-with-done). The proposed search would favor exact phrases and distinctive words. For a weak match, a prompt would highlight “send,” show the project and deadline, and point out that “invoice” was missing.

You could recognize the mismatch at a glance and press <kbd>Enter</kbd> to cancel. An explicit task ID would still take the direct path. In a script, a weak match would return the candidate without completing it.

### Review hotkey captures later

With an optional inbox, the [global hotkey](integrations.md#global-hotkey) would still start and stop recording. A notification such as “Queued for paper · Awaiting review” would confirm where the capture went. Even a spoken request to complete an existing task would wait for approval.

Opening `taskvoice inbox` would show the project, capture time and a short preview. Selecting a capture would open the familiar Review screen, with any changes to the target task flagged. You could leave the rest for later.

### Retry without starting over

You say “Send the plots tomorrow” on Monday. If transcription fails and you [retry](undo-and-retry.md#what-retry-picks-up) on Wednesday, the proposed deadline would still be Tuesday, shown as overdue. If saving fails after Review, retry would reopen only the unsaved items with your edits intact. A retried question would keep its original project or all-project scope.

The retry list would show a preview and the step that failed. If the language model was unavailable, you could choose **Save transcript for later**. Selecting that entry later would resume at the step that turns text into proposals, skipping the recording and transcription steps.

### Add details to a matching task

You capture “Rerun the baseline with seed 42.” The existing [similar-task hint](capture.md#similar-task-hints) points to “Rerun the baseline.” Beside the match, Review would offer **Add a note**, **Update task** and **Keep separate**.

Selecting an option would preview the result on the card. You could see whether “seed 42” would become a note or part of the task description before saving. There would be no need to copy a task ID or look up the wording of the original.

## Planning and returning to work

### Pause and resume project work

Before switching projects, you could run `taskvoice pause` and say “The baseline passed. Next, compare the two tokenizer outputs.” On returning to the repository, `taskvoice resume` would show that note beside the task you were working on, related findings and changes since you paused.

The brief would lead with your own next step. [Repository detection](projects.md#how-the-project-is-chosen) would bring back the right note, and you could open the task directly without searching your history or remembering its ID.

### Work from the daily list

In [`today`](daily-use.md#plan-your-day), pressing <kbd>/</kbd> would filter the list as you type. Expanding a task would reveal its notes and actions for changing priority, setting a deadline or deferring it to a date you choose. Filters would let you inspect waiting tasks or focus on work due today.

The list would show the active filter and how to clear it, keeping the current selection anchored as tasks reorder or filter in place. Your next keypress would still act on the task you were just reading.

### Undo a selected change

Imagine you moved a deadline in the wrong project, then added two useful findings elsewhere. A history view would let you find the original change by project, time or source, expand it and select just the deadline. The [undo preview](undo-and-retry.md#preview-and-undo) would show the value to restore.

You could recognize the task by its description and see that the findings and any later tag changes would stay intact. If someone had changed the deadline again, the preview would show both dates and leave the conflict for you to resolve.

### Show what blocks a task

“Once the baseline finishes, update the table, then send the draft.” Review would show the tasks in order, with each prerequisite named. In `today`, “Update the table” would carry the label **Blocked by ‘Run the baseline’**. Finishing the baseline would make the next task available.

Selecting the blocker would take you straight to it. You could follow the same sequence you described aloud without learning Taskwarrior dependency syntax.

### Focus on a Git branch

Switching back to a branch often means remembering why you made a change. A **Current branch** filter would bring together findings recorded on that branch and tasks you explicitly linked to it. The filter would use the branch name Git already knows.

The branch name and a **Show whole project** action would stay visible together. You could narrow the list temporarily while keeping shared project work easy to find.

### Capture recurring tasks

“Every Monday, review open pull requests.” Review would show the repeat rule in ordinary language and preview the next dates. You could correct the weekday before saving the series.

When rescheduling, you would choose **This occurrence** or **Future occurrences**. The preview would update immediately, making it clear whether moving one review also moves the following ones.

### Find work that fits your time

You could add “about 15 minutes” when capturing a task, then ask “What fits before my meeting in 20 minutes?” Taskvoice would show ready tasks within that budget, with your estimates beside them.

The daily view would offer the same time filter. Tasks without estimates would be listed separately, so you could see what the suggestion was based on and use the feature without estimating your whole backlog.

## Findings and decisions

### Search findings by exact terms

The current [findings search](daily-use.md#search-findings) ignores very short words. An exact search would preserve technical strings such as `LR`, `C++` and `lr=1e-2`. It would highlight the match in the description or annotation and let you narrow the results by date, tag or branch.

You could paste a value directly from a log. From a result, you could open a related task, create a follow-up or point to a newer finding that supersedes it. The original observation would remain available for comparison.

### Check the sources behind an answer

You ask “Why did we keep the old tokenizer?” [`ask`](daily-use.md#ask-questions) would link each claim to the supporting task or finding. If you included meetings, it could also point to a decision or a timestamped passage. Taskvoice would check that every reference points to a record it actually retrieved.

Selecting a reference would reveal the original words beside the answer. If two runs disagreed, you could compare them. If the available records gave no reason for the decision, the answer would say so and show the scope searched.

### Compare experiments

You say “At learning rate 0.001, accuracy reached 87.3 percent. Try 0.0005 next.” Review would propose a finding with the parameter, measurement and Git revision, plus a separate follow-up task. An experiment view would line up comparable runs and flag missing values or different test conditions.

You could start with an ordinary finding and check the extracted numbers against your own words. Opening a row would reveal the original finding, so you could investigate a surprising result without maintaining a separate spreadsheet.

## Meetings and coding agents

### Review meeting notes before sharing

The [saved meeting notes](meetings.md#what-the-summary-contains) currently include the transcript and proposed actions. A review step would let you check owners, follow a decision back to its recording time and regenerate a single section while keeping your other edits. The notes would distinguish discussed actions from tasks actually saved.

A **Shareable copy** preview would show the exact text to export, with the transcript omitted by default. You could check the recipient’s copy while keeping the full record for yourself. Exporting would create a file locally.

### Prepare the next meeting

Before a weekly sync, you could select the previous meeting and choose **Prepare follow-up**. The draft agenda would group outstanding commitments by owner, show what was completed and bring forward unanswered questions.

Each entry would link to its task or the earlier discussion, so you could check progress without searching through old notes. Removing a resolved question would change only the draft agenda.

### Choose what a coding agent can do

When connecting a [coding agent](coding-agents.md#how-tool-calls-behave), you could restrict it to the current project, exclude transcripts and choose **Read only**, **Propose changes** or **Allow changes**. A preview would show what the agent could read and change.

Proposals would appear in Review with the agent named. Related changes could be accepted together and undone together. The same Review and history controls would work for your own captures and the agent’s proposals.

## Speech and recording

### Remember corrected spellings

After you correct “Laura” to “LoRA,” Review could offer **Remember LoRA for this project**. Accepting would add the term to the [project vocabulary](projects.md#per-repository-settings) used to guide future transcription. You could also choose a global spelling hint or keep the correction local to this capture.

The offer would appear where you made the correction. Choosing the project hint would keep “LoRA” out of the vocabulary hints when you dictate “Call Laura” in another project. You could remove the hint from the vocabulary list at any time.

### Correct a proposal by voice

With a card selected, you could say “Make that next Friday and give it high priority.” Only that card would change. You could also correct a misheard transcript and ask taskvoice to regenerate the proposals, with the previous draft available to restore.

The selected card gives “that” a visible meaning. Changed fields would be highlighted, and saving would still require the usual confirmation.

### Check what the microphone heard

Alongside the existing waveform, a warning could tell you when the input is too quiet or distorted. A short playback option would let you check a recording. An optional spoken test in `doctor` would show how your configured server transcribes a sentence you know.

You could hear the issue and check the fix without interpreting audio levels. If you enabled automatic stopping after silence, a visible countdown would let you continue speaking or pause deliberately.

### Review a capture hands-free

In an optional spoken Review, taskvoice would read each proposed action, including its project and deadline. You could say “keep,” “skip,” “repeat” or “change the date.” A final readback would summarize the selected changes and wait for an explicit “save.”

The spoken choices mirror the cards on screen. You could repeat one item without replaying the whole capture, and silence would leave the draft uncommitted.

### Capture on a phone

A phone companion would let you record a thought offline and transfer it to your paired computer later. The recording would keep its original time and an optional project choice. The computer would process it through your configured servers and place the result in the inbox.

The phone would show **Saved on phone**, **Transferred** or **Ready for review**. You could tell when the idea reached your computer and use the same Review screen as for a hotkey capture.

## How to check ease of use

Ask someone new to taskvoice to try these scenarios without telling them which keys or commands to use. Watch where they hesitate and ask what they expect to happen before they confirm.

| Scenario | What would show that the design works |
| --- | --- |
| Skip a personal reminder, then correct a work deadline in the editor. | The user can predict the saved task and its annotation. The personal reminder appears in neither. |
| Try to complete “Send invoice” when the only task is “Send manuscript.” | The user spots the mismatch and leaves the manuscript task open. |
| Capture a task with the hotkey while busy. | The user can tell whether it is queued or already saved and can find it later. |
| Retry Monday’s “tomorrow” capture on Wednesday. | The user recognizes Tuesday as the intended deadline and can decide whether to move it. |
| Undo a deadline change after adding a tag. | The user can identify the field being restored and verify that the tag survives. |
| Check why a team made a decision. | The user can reach the original passage and tell whether it supports the answer. |

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Undo and retry](undo-and-retry.md)
