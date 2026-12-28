# Keyboard reference

Find the keys of the screen you are on, and what happens to your input when you leave it.

[Recording](#recording) · [Transcribing and sorting](#transcribing-and-sorting) · [Review](#review) · [Meeting](#meeting-recording) · [Today](#today) · [Triage](#triage) · [Plain mode](#plain-mode) · [Discarding](#discarding) · [Changed keys](#changed-keys)

The key bar at the bottom shows the most useful keys. <kbd>?</kbd> lists every key in Review, Today and Triage. When the window is too narrow for `[?]`, the bar ends with `…`; in a very narrow one it keeps only the main action and the way out, such as `[Enter] save · [Esc] discard`. If the window is too small to show the selected task, the keys that change it do nothing until you enlarge it.

> In **Review**, <kbd>Enter</kbd> saves every item that is not skipped, including those outside the visible area. In **Today** and **Triage**, <kbd>d</kbd> marks a task done at once.

## Recording

`taskvoice`, `taskvoice record`, and `taskvoice ask` without a typed question.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Finish the recording. The key bar names what comes next: `review`, `save` (with `--yes`) or `ask` |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Discard. A longer recording asks first ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard at once |

## Transcribing and sorting

While taskvoice transcribes a capture, sorts it into tasks or answers a question:

| Key | Action |
| --- | --- |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Discard the capture, or leave the question. A longer microphone capture asks first ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | The same, at once |

While a meeting is transcribed or summarized, these keys stop the work and keep the recording or the transcript ([Record and summarize meetings](meetings.md)).

### When the model cannot sort your words

[This question](capture.md#when-the-model-cannot-sort-a-capture) comes before Review. Keys pressed before it appears do not answer it.

| Key | Action |
| --- | --- |
| <kbd>r</kbd> | Ask the model again |
| <kbd>Enter</kbd> | Review the words as one task |
| <kbd>s</kbd> | Keep them in the [inbox](capture.md#review-captures-later-the-inbox) and exit |
| <kbd>Esc</kbd> or <kbd>q</kbd>, then <kbd>y</kbd> | Discard them. <kbd>Ctrl</kbd>+<kbd>C</kbd> does it at once |

## Review

See [the Review screen](capture.md#the-review-screen) for the labels on the items and how to change one. The key bar shows only keys that act on the selected item. A key that does not apply says why in the line above the bar.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Save the items that are not skipped |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select an item (with more than one item) |
| <kbd>g</kbd>/<kbd>G</kbd> or <kbd>Home</kbd>/<kbd>End</kbd> | Select the first or last item |
| <kbd>Space</kbd> | Skip the selected item, or bring it back (with more than one item) |
| <kbd>e</kbd> or <kbd>Tab</kbd> | Change the selected item in place: title or note, due, wait, priority, project and tags, as its kind allows ([keys in the form](#changing-an-item-in-place)) |
| <kbd>E</kbd> | Edit all items and the transcript in your editor, or open a draft with a mistake again ([Edit everything in your editor](capture.md#edit-everything-in-your-editor)) |
| <kbd>a</kbd> | When a new item looks like an open task: add it to that task as a note, then update the task instead, then keep it separate ([Similar-task hints](capture.md#similar-task-hints)) |
| <kbd>t</kbd> | Switch between task and finding (new tasks and findings) |
| <kbd>p</kbd> | Cycle through H, M, L and no priority (new tasks and changes to a task) |
| <kbd>u</kbd> | Undo the last change made in Review, a skip or an edit in the editor included |
| <kbd>m</kbd> | Remember the name or term your last change corrected (offered only then; see [Remember corrected spellings](capture.md#remember-corrected-spellings)) |
| <kbd>v</kbd> | Show the whole transcript when it is longer than the lines above the items |
| <kbd>c</kbd> | Show or hide the `task` commands that will run |
| <kbd>r</kbd> | Record again (microphone captures only) |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Ask whether to discard or leave, then <kbd>y</kbd> does it ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard or leave at once |

### Changing an item in place

<kbd>e</kbd> or <kbd>Tab</kbd> opens the selected item's fields beneath its title. Only the fields its kind uses are offered: a finding has no dates or priority, a note has only its text, and starting or stopping a task has nothing to fill in.

| Key | Action |
| --- | --- |
| Typing | Changes the focused field. <kbd>←</kbd>/<kbd>→</kbd>, <kbd>Home</kbd>/<kbd>End</kbd> (or <kbd>Ctrl</kbd>+<kbd>A</kbd>/<kbd>E</kbd>) move; <kbd>Ctrl</kbd>+<kbd>U</kbd> clears what is before the cursor, <kbd>Ctrl</kbd>+<kbd>K</kbd> what is after it, and <kbd>Ctrl</kbd>+<kbd>W</kbd> the word before it |
| <kbd>Tab</kbd> or <kbd>↓</kbd> | Keep the field and go to the next one |
| <kbd>Shift</kbd>+<kbd>Tab</kbd> or <kbd>↑</kbd> | Keep the field and go to the previous one |
| <kbd>Enter</kbd> | Apply the changes to the item. Nothing is saved until you save in Review |
| <kbd>Esc</kbd> | Close the fields and leave the item as it was |

Dates take the same forms as `taskvoice add --due`: `today`, `tomorrow`, a weekday such as `fri` or `friday` (the next one, never today), `next week` (in 7 days), `+3d`, `+2w`, or `2026-12-24` (add `T14:30` for a time). A value that does not fit keeps the field open with the reason. An empty field means none; for a change to an existing task it keeps the task's value, and `-` clears it. Changed fields show `old → new` on the item.

## Meeting recording

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Finish and save the recording, then transcribe and summarize it |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>m</kbd> | Bookmark this moment |
| <kbd>b</kbd>, <kbd>B</kbd> or <kbd>M</kbd> | Bookmark it with a note: <kbd>Enter</kbd> saves the note, <kbd>Esc</kbd> drops it |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard the recording. A longer recording asks first |

## Today

`taskvoice today`. The keys work in the interactive view, which takes the whole terminal window until you leave. With `--plain`, or with its output redirected, `today` prints a list instead.

| Key | Action |
| --- | --- |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select a task |
| <kbd>g</kbd>/<kbd>G</kbd> or <kbd>Home</kbd>/<kbd>End</kbd> | Select the first or last task |
| <kbd>Enter</kbd> | Show or hide the selected task's details: dates, tags, notes and issue link |
| <kbd>s</kbd> | Start or stop |
| <kbd>d</kbd> | Done |
| <kbd>w</kbd> | Wait 7 days (hide the task until then). An active task is stopped too, and the status line warns when the due date passes meanwhile |
| <kbd>W</kbd> | Wait 30 days |
| <kbd>p</kbd> | Cycle through H, M, L and no priority |
| <kbd>a</kbd> | Type a note: <kbd>Enter</kbd> saves it, <kbd>Esc</kbd> discards only the note |
| <kbd>e</kbd> | Change the title: <kbd>Enter</kbd> saves it, <kbd>Esc</kbd> keeps the old one |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete. Only <kbd>y</kbd> deletes; any other key, <kbd>Esc</kbd> and <kbd>q</kbd> included, keeps the task |
| <kbd>u</kbd> | Undo this screen's last change, then the one before |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

While you type a note or title, the line edits like [a field in Review](#changing-an-item-in-place).

## Triage

`taskvoice triage` shows one card per [untouched task](daily-use.md#revisit-neglected-tasks), in a window of its own like Today. With `--plain`, or with its output redirected, it prints a list instead.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> or <kbd>n</kbd> | Keep the task as it is and show the next card |
| <kbd>↓</kbd> or <kbd>j</kbd> | Show the next card (keeps this one) |
| <kbd>↑</kbd> or <kbd>k</kbd> | Go back to the previous card |
| <kbd>g</kbd>/<kbd>G</kbd> or <kbd>Home</kbd>/<kbd>End</kbd> | Go to the first or last card; the ones in between do not count as kept |
| <kbd>d</kbd> | Done, and show the next card |
| <kbd>s</kbd> | Start or stop, and show the next card |
| <kbd>w</kbd>, <kbd>W</kbd> | Wait 7 or 30 days, and show the next card |
| <kbd>p</kbd> | Cycle through H, M, L and no priority; the card stays |
| <kbd>a</kbd>, <kbd>e</kbd> | Type a note, or change the title, as in Today; the card stays |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete. Only <kbd>y</kbd> deletes; any other key keeps the task |
| <kbd>u</kbd> | Undo this screen's last change, then the one before |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

After the last card, Triage waits on a closing card: <kbd>Enter</kbd> or <kbd>q</kbd> quits, <kbd>k</kbd> goes back and <kbd>u</kbd> still undoes. A card you changed stays in the list with its new state.

### Undo and selection in Today and Triage

After each change the status line names the task and what happened, such as `✓ Done: Send draft · [u] undo`. <kbd>u</kbd> takes back exactly that change, even when another terminal, the hotkey or a coding agent saved something since; their changes stay for `taskvoice undo`. When the task was changed again elsewhere in the meantime, undo refuses and says why, instead of overwriting that change. Each change is also its own step for `taskvoice undo` (keeping a task makes no change). See [Undo changes and recover failed captures](undo-and-retry.md).

The selection stays on the task you were reading when the list is reordered or the window is resized. When the task leaves the list, the next one is selected.

Keys are lower case, except <kbd>W</kbd> and <kbd>G</kbd>. Another capital letter does nothing, and the status line asks whether Caps Lock is on.

With [`behavior.single_active`](configuration.md#all-settings) turned on, starting a task stops the other active tasks of the list in the same change, so one undo restarts them.

## Plain mode

With `--plain`, prompts use lines of text. To have that every time, for a screen reader or a log that should stay readable, set `ui.plain = true` in the [config file](configuration.md) or `TASKVOICE_PLAIN=1`.

| Screen | What to type |
| --- | --- |
| Recording | <kbd>Enter</kbd> finishes. There is no key to pause or discard. <kbd>Ctrl</kbd>+<kbd>C</kbd> stops taskvoice; what you said can wait in the inbox then |
| The model cannot sort your words | `r` asks the model again, <kbd>Enter</kbd> reviews the words as one task and `d` discards them. `s` or any other answer keeps them in the inbox |
| Review | A numbered list with the same labels and dates as the cards, then a question such as `Save 3 items?`. <kbd>Enter</kbd> or `y` saves them, `n` saves nothing and `e` goes through them |
| Meeting recording | <kbd>Enter</kbd> finishes |
| Today, Triage | They print a list and ask nothing |

With `e`, Review asks about one item at a time: <kbd>Enter</kbd> keeps it, `n` skips it and `e` asks for each of its fields. There, <kbd>Enter</kbd> keeps a value, `-` clears it, and a date that does not fit is asked for again. Then the list and the question come back.

To try the plain question, answer `n` to leave without saving:

```bash
taskvoice --plain text "Send the draft tomorrow."
```

After you stop a microphone capture in plain mode, check the [inbox](capture.md#review-captures-later-the-inbox) for it. Stopping a spoken `ask` question drops the recording.

[Scripts without a terminal](scripting.md#running-without-a-terminal) don’t get a prompt.

## Discarding

This is what <kbd>Esc</kbd> and <kbd>Ctrl</kbd>+<kbd>C</kbd> do on the interactive screens. <kbd>q</kbd> works like <kbd>Esc</kbd>.

| Screen | <kbd>Esc</kbd> | <kbd>Ctrl</kbd>+<kbd>C</kbd> |
| --- | --- | --- |
| Recording a capture or a spoken question | Discards a short recording. Asks first for a longer one | Discards at once |
| Transcribing and sorting | Asks first for a longer microphone capture. Discards anything else at once | Discards at once |
| The model cannot sort your words | Asks first; discards at once when no task was found, or leaves if already in the inbox | Discards at once |
| Review | Always asks first | Discards or leaves at once |
| Recording a meeting | Discards a short recording. Asks first for a longer one | Same as <kbd>Esc</kbd> |
| Transcribing or summarizing a meeting | Stops at once and keeps the recording or the transcript | Same as <kbd>Esc</kbd> |

When taskvoice asks first, a question replaces the key bar, such as "Discard this capture? [y] yes · [Esc] keep reviewing". The question also says when nothing would be lost, as for a capture from the inbox. Recording, transcribing and sorting go on meanwhile.

- To discard or leave, press <kbd>y</kbd>.
- To carry on, press <kbd>n</kbd>, or <kbd>Esc</kbd> again. Holding <kbd>Esc</kbd> down or tapping it twice quickly leaves the question open, so a repeated key never discards.
- Other keys do nothing while the question is open. While recording, <kbd>Enter</kbd> still finishes the recording.

### What happens to your input

| Input | After discarding or leaving |
| --- | --- |
| Microphone capture | The recording is deleted |
| Meeting recording | The recording is deleted. Parts of it may already have reached the speech server |
| Audio file (`--file`) | The file stays where it is |
| Typed text | The text may remain in your shell history |
| Capture from the inbox | It stays in the inbox until you [discard it there](capture.md#review-captures-later-the-inbox) |
| Review after a meeting | No tasks are saved. The meeting note stays |

The command says what is safe, such as "Nothing was saved.", and ends with exit code 0 ([Scripting](scripting.md)).

## Changed keys

<details>
<summary>Upgrading from 0.2.2 or 0.1.1? Expand to see which keys changed</summary>

### Changed since 0.2.2

| Screen | Key | 0.2.2 | Now |
| --- | --- | --- | --- |
| Review | <kbd>e</kbd> | Opened your editor | Changes the item in place, like <kbd>Tab</kbd>. The editor is on <kbd>E</kbd> |
| Review | <kbd>g</kbd>, <kbd>G</kbd> | Switched between no project and the current one | Select the first or last item. Change the project with <kbd>e</kbd> |
| Review | <kbd>x</kbd> | Skipped, like <kbd>Space</kbd> | Nothing; use <kbd>Space</kbd> |
| The model cannot sort your words | <kbd>r</kbd> | Nothing | Asks the model again |
| Transcribing, sorting, answering | <kbd>q</kbd> | Nothing | Works like <kbd>Esc</kbd> |
| Meeting recording and summary | <kbd>q</kbd> | Nothing | Works like <kbd>Esc</kbd> |
| Triage | <kbd>p</kbd>, <kbd>a</kbd>, <kbd>e</kbd> | Changed the task and showed the next card | Change the task and stay on its card |

### Changed since 0.1.1

These are the changes in Today and Triage.

| Screen | Key | 0.1.1 | Now |
| --- | --- | --- | --- |
| Today | <kbd>W</kbd> | Wait 7 days | Wait 30 days, as in Triage |
| Today | <kbd>Enter</kbd> | Nothing | Show the task's details |
| Today | <kbd>a</kbd> | Note typed below the screen | Note typed on the screen; <kbd>Esc</kbd> discards only the note |
| Triage | <kbd>k</kbd>, <kbd>K</kbd> | Keep | <kbd>k</kbd> goes back one card; <kbd>K</kbd> does nothing. Keep is <kbd>n</kbd> or <kbd>Enter</kbd> |
| Triage | <kbd>p</kbd> | Set priority H | Cycle H, M, L, none (from no priority the first press sets H) |
| Triage | <kbd>j</kbd> | Nothing | Next card |
| Both | <kbd>D</kbd>, <kbd>X</kbd>, <kbd>A</kbd>, <kbd>S</kbd>, <kbd>Y</kbd> | Same as the lowercase key | Nothing; use the lowercase key |
| Both | <kbd>u</kbd>, <kbd>e</kbd>, <kbd>?</kbd> | Nothing | Undo, edit the title, list the keys |

No key that did nothing in 0.1.1 marks a task done or deletes it. Every change needs a fresh key press: holding a key down only moves the selection.

</details>

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Scripting, JSON output and exit codes](scripting.md)
