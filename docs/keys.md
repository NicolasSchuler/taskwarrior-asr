# Keyboard reference

For daily users: look up every key on each taskvoice screen, and how discarding works.

The key bar at the bottom of each screen is the main reference. On a narrow terminal, most screens shorten it and end it with `…`; the meeting recording bar is never shortened.

Today, Triage and Review keep the selected task or item in view as text wraps. When space runs out, the position indicator shows which item is selected. Enlarge the window to see more text or restore actions if the terminal is too small. Review commits all unskipped items, including those outside the visible area.

## Recording

`taskvoice`, `taskvoice record`, and `taskvoice ask` without a typed question.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Stop and send |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Discard; a longer recording asks first ([Discarding](#discarding)) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard at once |

## Transcribing and structuring

These screens show progress but no key bar.

| Key | Action |
| --- | --- |
| <kbd>Esc</kbd> | Cancel; a longer microphone capture asks first (spoken `ask` questions cancel at once) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Cancel at once |

<kbd>q</kbd> does not cancel here.

## Review

How to use these keys is explained in [The Review screen](capture.md#the-review-screen).

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Commit the items that are not skipped |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select an item (with more than one item) |
| <kbd>x</kbd> or <kbd>Space</kbd> | Skip or unskip the selected item (with more than one item) |
| <kbd>t</kbd> | Switch between task and finding (new tasks and findings) |
| <kbd>g</kbd> | Switch between global and the current project (new tasks and findings) |
| <kbd>p</kbd> | Cycle the priority: H, M, L, none (new tasks and updates) |
| <kbd>d</kbd> | Show or hide the `task` commands that will run |
| <kbd>e</kbd> | Edit all items and the transcript in `$VISUAL` or `$EDITOR` (default `vi`) |
| <kbd>r</kbd> | Re-record (microphone captures only) |
| <kbd>Esc</kbd> or <kbd>q</kbd> | Discard; always asks first |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard at once |

## Meeting recording

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Finish, then transcribe and summarize |
| <kbd>Space</kbd> | Pause or resume |
| <kbd>m</kbd> | Bookmark this moment |
| <kbd>b</kbd>, <kbd>B</kbd> or <kbd>M</kbd> | Bookmark with a label: type it, then <kbd>Enter</kbd> saves and <kbd>Esc</kbd> cancels |
| <kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Discard the recording; a longer recording asks first |

<kbd>q</kbd> does not cancel a meeting. Canceling later, while the meeting is transcribed or summarized, keeps the session so you can resume it ([Record and summarize meetings](meetings.md)).

## Today

`taskvoice today`. The keys work in the full-screen view only; with `--plain`, or with its output redirected, `today` prints a list instead.

| Key | Action |
| --- | --- |
| <kbd>↑</kbd>/<kbd>↓</kbd> or <kbd>k</kbd>/<kbd>j</kbd> | Select a task |
| <kbd>s</kbd> | Start or stop |
| <kbd>d</kbd> | Done |
| <kbd>w</kbd> | Wait 7 days (hide the task until then) |
| <kbd>a</kbd> | Annotate: type a note, then press <kbd>Enter</kbd> |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete (<kbd>y</kbd> or <kbd>Y</kbd> confirms; any other key cancels) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

## Triage

`taskvoice triage` shows one card per stale task. Like `today`, it prints a list instead with `--plain` or redirected output.

| Key | Action |
| --- | --- |
| <kbd>d</kbd> | Done |
| <kbd>w</kbd> | Wait 7 days |
| <kbd>W</kbd> | Wait 30 days |
| <kbd>p</kbd> | Set priority H |
| <kbd>k</kbd>, <kbd>K</kbd> or <kbd>Enter</kbd> | Keep it and go to the next card |
| <kbd>x</kbd>, then <kbd>y</kbd> | Delete (<kbd>y</kbd> or <kbd>Y</kbd> confirms; any other key cancels) |
| <kbd>Esc</kbd>, <kbd>q</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> | Quit |

Each change in `today` and `triage` is its own step for `taskvoice undo` (keeping a task with <kbd>k</kbd> makes no change). See [Undo changes and recover failed captures](undo-and-retry.md).

## Plain mode

With `--plain`, the screens become line-oriented:

| Screen | What to type |
| --- | --- |
| Recording | <kbd>Enter</kbd> stops. No key pauses or discards. <kbd>Ctrl</kbd>+<kbd>C</kbd> ends the process, and the recording is lost. |
| Review | A numbered list and a `Commit? [Y/n]` prompt. <kbd>Enter</kbd>, `y` or `yes` commits every item; any other answer discards them. Items cannot be changed. |
| Meeting recording | <kbd>Enter</kbd> finishes. |
| Today, triage | They print a list; no keys. |

```bash
taskvoice --plain text "remind me to email the co-authors by Friday, and log that warmup 500 fixed the loss spikes"
```

Example output, answered with `n`:

```text
Proposed 2 item(s):
  1. [Update] #4 Email the co-authors about the deadline -> Email co-authors about the deadline by Friday (proj:paper · due:2026-12-11T23:59:59)
  2. [Finding] Warmup 500 fixed the loss spikes (proj:paper)
Commit? [Y/n]: n
Cancelled.
```

Without a terminal at all, there is no prompt; see [Scripting](scripting.md).

## Discarding

Discarding throws a capture away before anything reaches Taskwarrior. To protect longer recordings and reviewed items, the first press of a cancel key sometimes only asks.

| Screen | First <kbd>Esc</kbd> | <kbd>Ctrl</kbd>+<kbd>C</kbd> |
| --- | --- | --- |
| Recording (a capture or a spoken question) | Discards a short recording; asks first for a longer one | Discards at once |
| Transcribing and structuring | Asks first only for a longer microphone capture; cancels spoken `ask` questions and everything else at once | Cancels at once |
| Review | Always asks first | Discards at once |
| Meeting recording | Discards a short recording; asks first for a longer one | Same as <kbd>Esc</kbd> |

While recording a capture or a spoken question, and in Review, <kbd>q</kbd> works like <kbd>Esc</kbd>.

When taskvoice asks first, a notice appears, such as "Press Esc or q again to discard the recording…". Recording, transcription and structuring continue meanwhile. Then:

- To discard, press a cancel key again. It must be a separate press after a short pause: holding the key down or a quick double tap does not count.
- To carry on, press any other key; the notice goes away. While recording, <kbd>Enter</kbd> instead stops and sends the recording, or finishes and saves a meeting.

What happens to the input:

| Input | After discarding |
| --- | --- |
| Microphone capture | The recording is deleted for good |
| Meeting recording | The recording and its session are deleted for good |
| Audio file (`--file`) | The file stays where it is |
| Typed text | Nothing is saved; the text is still in your shell |
| Capture you are retrying | It stays saved for the next `taskvoice retry` |
| Meeting Review | Nothing is committed; the summary stays saved |

A discard ends the command with exit code 0 ([Scripting](scripting.md)).

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Scripting, JSON output and exit codes](scripting.md)
