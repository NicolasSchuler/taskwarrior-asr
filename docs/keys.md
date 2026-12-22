# Keyboard reference

Choose the screen you’re on to find a shortcut or check what happens when you cancel.

[Recording](#recording) · [Processing](#transcribing-and-structuring) · [Review](#review) · [Meeting](#meeting-recording) · [Today](#today) · [Triage](#triage) · [Plain mode](#plain-mode) · [Discarding](#discarding)

A `…` at the end of the key bar means some shortcuts are hidden. Make the terminal wider to see more, or press <kbd>?</kbd> in Review, Today or Triage to list every key. In a very narrow terminal (about 30 columns) the bar keeps only the main action and cancel, written short, such as `Enter commit · Esc cancel`; Review keeps `? help` between them from about 36 columns. Long tasks wrap beneath their own text, and Today, Triage and Review keep the selection in view as they wrap. If actions are unavailable, enlarge the window.

> In **Review**, <kbd>Enter</kbd> saves every unskipped item, including those outside the visible area. In **Today**, <kbd>d</kbd> completes a task immediately; in Review it only says that the proposed commands are on <kbd>c</kbd>.

## Recording

`taskvoice`, `taskvoice record`, and `taskvoice ask` without a typed question.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Stop and send |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Discard. A longer recording asks first ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard at once |

## Transcribing and structuring

These screens show progress but no key bar.

| Key | Action |
| --- | --- |
| <kbd>Esc</kbd> | Cancel. A longer microphone capture asks first (spoken `ask` questions cancel at once) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Cancel at once |

<kbd>q</kbd> does not cancel here.

### When the model cannot structure your words

[This question](capture.md#when-the-llm-cannot-structure-a-capture) comes before Review. Keys pressed while the words were being structured do not answer it.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Review the words as one task |
| <kbd>s</kbd> | Save them for `taskvoice retry` and exit |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard them |

## Review

See [an example of Review](capture.md#the-review-screen) for the item labels and how to change an item. The key bar shows only the keys that act on the selected item; a key that does not apply says why in the line above the items.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Commit the items that are not skipped |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select an item (with more than one item) |
| <kbd>Space</kbd> or <kbd>x</kbd> | Skip or unskip the selected item (with more than one item) |
| <kbd>a</kbd> | When a new item looks like an open task: add it to that task as a note, then update the task instead, then keep it separate ([Similar-task hints](capture.md#similar-task-hints)) |
| <kbd>Tab</kbd> | Change the selected item's fields in place: title or note, due, wait, priority, project and tags, as its kind allows ([keys in the form](#changing-an-item-in-place)) |
| <kbd>t</kbd> | Switch between task and finding (new tasks and findings) |
| <kbd>g</kbd> | Switch between global and the current project (new tasks and findings) |
| <kbd>p</kbd> | Cycle through H, M, L and no priority (new tasks and updates) |
| <kbd>u</kbd> | Undo the last change made in Review (a skip, a field, <kbd>t</kbd>, <kbd>g</kbd>, <kbd>p</kbd> or an edit in the editor) |
| <kbd>m</kbd> | Remember a name or term your last change corrected, such as “Laura” to “LoRA” (offered only then; see [Remember corrected spellings](capture.md#remember-corrected-spellings)) |
| <kbd>e</kbd> | Edit all items and the transcript in `$VISUAL` or `$EDITOR` (default `vi`), or open a draft with a mistake again |
| <kbd>v</kbd> | Show the whole transcript when it is longer than the two lines above the items |
| <kbd>c</kbd> | Show or hide the `task` commands that will run |
| <kbd>r</kbd> | Re-record (microphone captures only) |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Ask whether to discard, then <kbd>y</kbd> discards ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard at once |

### Changing an item in place

<kbd>Tab</kbd> opens the selected item's fields beneath its title. Only the fields its kind uses are offered: a finding has no dates or priority, a note has only its text, and starting or stopping a task has nothing to fill in.

| Key | Action |
| --- | --- |
| Typing | Changes the focused field. <kbd>←</kbd>/<kbd>→</kbd>, <kbd>Home</kbd>/<kbd>End</kbd> (or <kbd>Ctrl</kbd>+<kbd>A</kbd>/<kbd>E</kbd>) move; <kbd>Ctrl</kbd>+<kbd>U</kbd> clears, <kbd>Ctrl</kbd>+<kbd>W</kbd> deletes a word |
| <kbd>Tab</kbd> or <kbd>↓</kbd> | Keep the field and go to the next one |
| <kbd>Shift</kbd>+<kbd>Tab</kbd> or <kbd>↑</kbd> | Keep the field and go to the previous one |
| <kbd>Enter</kbd> | Keep the field and save the item |
| <kbd>Esc</kbd> | Close the fields and leave the item as it was |

Dates take the same forms as `taskvoice add --due`: `today`, `tomorrow`, a weekday such as `fri` or `friday` (the next one, never today), `+3d`, `+2w`, or `2026-12-24` (add `T14:30` for a time). A value that does not fit keeps the field open with the reason. An empty field means none; for a change to an existing task it keeps the task's value, and `-` clears it. Changed fields show `old → new` on the item.

## Meeting recording

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Finish, then transcribe and summarize |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>m</kbd> | Bookmark this moment |
| <kbd>b</kbd>, <kbd>B</kbd> or <kbd>M</kbd> | Type a bookmark label, then <kbd>Enter</kbd> saves and <kbd>Esc</kbd> cancels |
| <kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard the recording. A longer recording asks first |

<kbd>q</kbd> does not cancel a meeting. Canceling later, while the meeting is transcribed or summarized, keeps the session so you can resume it ([Record and summarize meetings](meetings.md)).

## Today

`taskvoice today`. The keys work in the interactive view, which takes the whole terminal window until you leave. With `--plain`, or with its output redirected, `today` prints a list instead.

| Key | Action |
| --- | --- |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select a task |
| <kbd>g</kbd>/<kbd>G</kbd> or <kbd>Home</kbd>/<kbd>End</kbd> | Select the first or last task |
| <kbd>Enter</kbd> | Show or hide the selected task's notes, tags and dates |
| <kbd>s</kbd> | Start or stop |
| <kbd>d</kbd> | Done |
| <kbd>w</kbd> | Wait 7 days (hide the task until then). An active task is stopped too, and the status line warns when the due date passes meanwhile |
| <kbd>W</kbd> | Wait 30 days |
| <kbd>p</kbd> | Cycle through H, M, L and no priority |
| <kbd>a</kbd> | Type a note: <kbd>Enter</kbd> saves it, <kbd>Esc</kbd> cancels the note and stays in Today |
| <kbd>e</kbd> | Change the title: <kbd>Enter</kbd> saves it, <kbd>Esc</kbd> keeps the old one |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete. Only <kbd>y</kbd> deletes; any other key, <kbd>Esc</kbd> and <kbd>q</kbd> included, keeps the task |
| <kbd>u</kbd> | Undo this screen's last change, then the one before |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

While you type a note or title, the line edits like [a field in Review](#changing-an-item-in-place): <kbd>←</kbd>/<kbd>→</kbd> and <kbd>Home</kbd>/<kbd>End</kbd> (or <kbd>Ctrl</kbd>+<kbd>A</kbd>/<kbd>E</kbd>) move, <kbd>Backspace</kbd> removes a character, <kbd>Ctrl</kbd>+<kbd>W</kbd> a word and <kbd>Ctrl</kbd>+<kbd>U</kbd> everything before the cursor.

## Triage

`taskvoice triage` shows one card per stale task, in a window of its own like Today. Like `today`, it prints a list instead with `--plain` or redirected output.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> or <kbd>n</kbd> | Keep the task as it is and show the next card |
| <kbd>↓</kbd> or <kbd>j</kbd> | Show the next card (keeps this one) |
| <kbd>↑</kbd> or <kbd>k</kbd> | Go back to the previous card |
| <kbd>g</kbd>/<kbd>G</kbd> or <kbd>Home</kbd>/<kbd>End</kbd> | Go to the first or last card; the ones in between do not count as kept |
| <kbd>d</kbd> | Done |
| <kbd>s</kbd> | Start |
| <kbd>w</kbd> | Wait 7 days |
| <kbd>W</kbd> | Wait 30 days |
| <kbd>p</kbd> | Cycle through H, M, L and no priority |
| <kbd>a</kbd>, <kbd>e</kbd> | Type a note, or change the title, as in Today |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete. Only <kbd>y</kbd> deletes; any other key keeps the task |
| <kbd>u</kbd> | Undo this screen's last change, then the one before |
| <kbd>?</kbd> | List every key; the next key closes the list (in a small window <kbd>↑</kbd>/<kbd>↓</kbd> scroll it) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

After the last card, Triage waits on a closing card: <kbd>Enter</kbd> or <kbd>q</kbd> finishes, <kbd>k</kbd> goes back and <kbd>u</kbd> still undoes. A card you changed stays in the list with its new state.

### Undo and selection in Today and Triage

After each change the status line names the task and what happened, such as `✓ completed Send draft · u undo`. <kbd>u</kbd> takes back exactly that change, even when another terminal, the hotkey or a coding agent saved something since; their changes stay for `taskvoice undo`. When the task was changed again elsewhere in the meantime, undo refuses and says why, instead of overwriting that change. Each change is also its own step for `taskvoice undo` (keeping a task makes no change). See [Undo changes and recover failed captures](undo-and-retry.md).

The selection stays on the task you were reading when the list is reordered or the window is resized. When the task leaves the list, the next one is selected.

Keys are lower case, except <kbd>W</kbd> and <kbd>G</kbd>. Another capital letter does nothing, and the status line asks whether Caps Lock is on.

With [`behavior.single_active`](configuration.md#all-settings) turned on, starting a task stops the other active tasks of the list in the same change, so one undo restarts them.

### Changed since 0.1.1

| Screen | Key | 0.1.1 | Now |
| --- | --- | --- | --- |
| Today | <kbd>W</kbd> | Wait 7 days | Wait 30 days, as in Triage |
| Today | <kbd>Enter</kbd> | Nothing | Show the task's details |
| Today | <kbd>a</kbd> | Note typed below the screen | Note typed on the screen; <kbd>Esc</kbd> cancels only the note |
| Triage | <kbd>k</kbd>, <kbd>K</kbd> | Keep | <kbd>k</kbd> goes back one card; <kbd>K</kbd> does nothing. Keep is <kbd>n</kbd> or <kbd>Enter</kbd> |
| Triage | <kbd>p</kbd> | Set priority H | Cycle H, M, L, none (from no priority the first press still sets H) |
| Triage | <kbd>j</kbd> | Nothing | Next card |
| Both | <kbd>D</kbd>, <kbd>X</kbd>, <kbd>A</kbd>, <kbd>S</kbd>, <kbd>Y</kbd> | Same as the lowercase key | Nothing; use the lowercase key |
| Both | <kbd>u</kbd>, <kbd>e</kbd>, <kbd>?</kbd> | Nothing | Undo, edit the title, list the keys |

No key that was harmless in 0.1.1 now completes or deletes a task, and delete still asks first. Every change needs a fresh key press: holding a key down only moves the selection.

## Plain mode

With `--plain`, prompts use lines of text. To have that every time, for a screen reader or a log that should stay readable, set `ui.plain = true` in the [config file](configuration.md) or `TASKVOICE_PLAIN=1`.

| Screen | What to type |
| --- | --- |
| Recording | <kbd>Enter</kbd> stops. There is no pause or discard key. <kbd>Ctrl</kbd>+<kbd>C</kbd> interrupts the process. A non-silent capture can be saved for retry. |
| The model could not structure your words | <kbd>Enter</kbd> reviews them as one task, `d` discards them, `s` or any other answer saves them for retry. |
| Review | A numbered list with the same labels and dates as the cards, what a commit saves, and a `Commit? [Y/n/e]` prompt. <kbd>Enter</kbd>, `y` or `yes` commits every item that is not skipped. `e` goes through the items one by one: at `Keep? [Y/n/e]`, <kbd>Enter</kbd> keeps the item, `n` skips it and `e` asks for each of its fields (<kbd>Enter</kbd> keeps a value, `-` clears it, and a date that does not fit is asked for again); then the list and the prompt come back. Any other answer discards the items. |
| Meeting recording | <kbd>Enter</kbd> finishes. |
| Today, triage | They print a list without shortcuts. |

After interrupting a microphone capture in plain mode, check [`taskvoice retry --list`](undo-and-retry.md#retry-a-saved-capture) for saved audio. Interrupting a spoken `ask` question drops the recording.

To try the plain prompt, use a terminal. Type `n` and press <kbd>Enter</kbd> at `Commit? [Y/n/e]` to leave without saving.

```bash
taskvoice --plain text "Send the draft tomorrow."
```

[Scripts without a terminal](scripting.md#running-without-a-terminal) don’t get a prompt.

## Discarding

The following keys apply to the interactive screens. In [plain mode](#plain-mode), an interrupt can leave a saved recording. On the interactive screens, discarding cancels the proposed task changes.

| Screen | First <kbd>Esc</kbd> | <kbd>Ctrl</kbd>+<kbd>C</kbd> |
| --- | --- | --- |
| Recording (a capture or a spoken question) | Discards a short recording. Asks first for a longer one | Discards at once |
| Transcribing and structuring | Asks first only for a longer microphone capture. Cancels spoken `ask` questions and everything else at once | Cancels at once |
| Review | Always asks first | Discards at once |
| Meeting recording | Discards a short recording. Asks first for a longer one | Same as <kbd>Esc</kbd> |

While recording a capture or a spoken question, and in Review, <kbd>q</kbd> works like <kbd>Esc</kbd>.

When taskvoice asks first, a question replaces the key bar, such as "Discard this capture? [y] yes · [Esc] keep reviewing". For a capture from the inbox or the retry queue it asks whether to leave Review and says that the capture stays. Recording, transcription and structuring continue meanwhile.

- To discard, press <kbd>y</kbd>.
- To carry on, press <kbd>n</kbd>, or the cancel key again. Holding the key down or tapping it twice quickly leaves the question open, so a repeated key never discards.
- Other keys do nothing while the question is open. While recording, <kbd>Enter</kbd> still stops and sends the recording, or finishes and saves a meeting.

### What happens to your input

| Input | After discarding |
| --- | --- |
| Microphone capture | taskvoice discards the recording |
| Meeting recording | taskvoice discards the local session. Chunks may already have reached the server |
| Audio file (`--file`) | The file stays where it is |
| Typed text | The text may remain in shell history |
| Capture you are retrying, or one from the inbox | It stays saved or in the inbox; `--drop` with its name deletes it |
| Meeting Review | Tasks stay unchanged. The summary stays saved |

A discard ends the command with exit code 0 ([Scripting](scripting.md)).

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Scripting, JSON output and exit codes](scripting.md)
