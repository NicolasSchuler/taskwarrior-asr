# Scripting, JSON output and exit codes

Use this guide to run taskvoice in a script, read its receipts and handle errors without duplicating a write.

[Without a terminal](#running-without-a-terminal) · [Waiting captures](#waiting-captures) · [JSON](#json-output) · [Receipts](#the-receipt) · [Exit codes](#exit-codes)

Start with a read-only command in your target repository.

```bash
taskvoice today --json
```

Check `scope` and the `ready` array. For example, an empty project called `unused` returns the following.

```json
{
  "active_count": 0,
  "failed_captures": 0,
  "ready": [],
  "scope": "unused",
  "waiting_count": 0
}
```

> **`--json` controls output only.** `add`, `note` and `done` save at once, with or without it. `--yes` makes a capture save without Review. If a command stops before delivering a receipt, [inspect Taskwarrior before retrying](undo-and-retry.md#if-a-write-might-have-succeeded).

## Output modes

- In a pipe or a file, a message is one line, whatever its length, and list rows are not wrapped. `standup`, `digest`, `context` and `meeting show` print plain Markdown there. On a terminal they are laid out and wrapped to fit.
- `--plain` prints results the same way on a terminal, without animations and color. Review becomes a question such as `Save 3 items? [Y/n/e]` ([Keyboard reference](keys.md#plain-mode)). `ui.plain = true` in the config file, or `TASKVOICE_PLAIN=1`, makes it permanent.
- `NO_COLOR` set to any value turns off color. `--json` does too.
- Only a terminal gets color, so piped output never contains escape codes.
- Color uses the terminal's default text color and its 16 standard colors, so it follows the terminal's light or dark theme. Colored accents are never bold, so terminals that show bold text in bright colors keep them readable on a light background, and warnings color only their `⚠`.
- `today` and `triage` print a plain list instead of their interactive view when stdout is not a terminal, and with `--plain`.

## Input from stdin

- `taskvoice text` reads its input from stdin when you give no text and stdin is piped. `add` and `note` do the same ([Daily commands](daily-use.md)).
- `taskvoice meeting --transcript -` reads a meeting transcript from stdin ([Record and summarize meetings](meetings.md)).

To sort piped text into tasks with a language model, add `--yes`. Use it only when you want the proposed changes saved without Review.

```bash
printf '%s\n' "Send the draft tomorrow." | taskvoice text --yes --json
```

## Running without a terminal

Review needs a terminal on both stdin and stderr. You can redirect stdout. Without a terminal, or with `--json`, taskvoice cannot ask, so a command that would have to ask refuses and exits with code 1.

- `taskvoice`, `record` and `text` need `--yes`, or `--dry-run` to [preview the proposals](#preview-a-capture). They refuse before recording or contacting a server.
- `inbox` needs the name of a failed capture and `--yes` ([Waiting captures](#waiting-captures)).
- `meeting` saves its note first. If it then has tasks to review, it refuses to save them. For [meeting scripts](meetings.md#from-scripts), choose `--no-tasks` for notes alone or `--yes` to save the tasks too.
- `meeting delete`, `meeting share -o PATH` and `trust` for settings you have not decided about need `--yes`.
- `done` with words that match several tasks needs `--first`, also with `--yes`.

<details>
<summary>See the error for a capture without a terminal</summary>

```bash
taskvoice text "Email the reviewers" </dev/null
```

```text
error: refusing to sort the text into tasks: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to save them without Review)
  hint: pass `-y` / `--yes` when invoking taskvoice non-interactively
```

</details>

## Waiting captures

`taskvoice inbox --json` lists every capture that [waits in the inbox](capture.md#review-captures-later-the-inbox), oldest first, or `[]`. It mixes two kinds, so filter on `kind`:

- `queued`: waits for Review, for example a recording from `import` or a change from the hotkey. Only a person can open it, in a terminal. `--yes` is refused.
- `failed`: saved after a failure. `taskvoice inbox NAME --yes` tries it again and saves the result without Review.

This saves every failed capture. It needs [jq](https://jqlang.org/).

```bash
taskvoice inbox --json | jq -r '.[] | select(.kind == "failed") | .name' |
  while read -r name; do taskvoice inbox "$name" --yes --json </dev/null; done
```

| Field | Meaning |
| --- | --- |
| `name`, `path` | The capture's file name, which `inbox NAME` takes, and its full path |
| `kind` | `queued` or `failed` |
| `captured_at`, `project` | When it was made, and its project or `null` |
| `source`, `source_file` | Where a queued capture came from: `hotkey`, `import` (with the recording's file name) or `agent`. `null` for a failed one |
| `step` | For a failed capture, the step that failed, in words. `null` for a queued one |
| `proposals` | How many changes are proposed, or `null` while the words are not sorted into tasks |
| `preview` | The start of the words, or `null` for a recording |
| `error` | Why the capture cannot be opened, or `null` |

Give scripts the name, not the number. Numbers change with the list, so a script cannot save or discard a capture by number. `taskvoice inbox NAME --drop` discards a capture of either kind for good, without asking.

`taskvoice retry` stays for existing scripts and is left out of `--help`. It knows failed captures only, takes the newest one without a name, and has its own `--list`, `--drop` and `--json`. It is also the way to preview a failed capture, with `retry NAME --dry-run`. Otherwise, use `inbox` in new scripts.

## Output streams and errors

- Lists, receipts, answers and JSON go to stdout.
- Errors, warnings, progress and the interactive screens go to stderr, so redirecting stdout captures only the results. A capture stays interactive with its stdout redirected.
- An error prints as an `error:` line, then any number of `caused by:` lines, then at most one `hint:` line, and the command exits with code 1. A usage error (a wrong flag) names the problem and exits with code 2.
- With `--json`, progress and most warnings stay off stderr. Errors still go there.
- When the reader of stdout stops early, as `head` does in `taskvoice findings | head -3`, taskvoice prints no error. A command that only prints (`findings`, `status`, `context`, `completions`, ...) exits with code 0. One that changes tasks or holds a screen exits with code 1; if a change was already saved, it says so on stderr, because the receipt was its only record (see [Signals](#signals)).
- Under `--overlay`, an error also sends a notification and keeps the Kitty overlay open until you press a key ([Hotkey, terminals and shell](integrations.md)).

## JSON output

The JSON shape depends on the command. Check the exit code and whether stdout is empty before parsing. Control characters inside strings, DEL and the C1 range included, are written as `\u00XX` escapes, so the JSON is safe to show in a terminal and parses to the same text. A capture that fails after `--yes` prints a [failure document](#when-a-capture-fails) and still exits with code 1.

| Commands | What the JSON holds |
| --- | --- |
| `taskvoice`, `record`, `text`, `inbox NAME`, `retry` (all with `--yes`), `add`, `note`, `done` | The [receipt](#the-receipt). A silent recording writes nothing to stdout (exit code 0). A saved spoken question prints the `ask` shape. `retry` with nothing to retry prints `{"retried": null}` |
| `text`, `record --file`, `retry` (all with `--dry-run`) | The [proposals](#preview-a-capture), with `dry_run: true` |
| `undo` | The receipt of the change it took back, with a `reversals` array ([Undo results](#undo-results)) |
| `inbox` (or `inbox --list`) | The [waiting captures](#waiting-captures) |
| `inbox NAME --drop` (or `inbox --drop --yes`) | The file discarded (`dropped`) and its `kind`, `queued` or `failed`. Bare `inbox --drop` prints `{"dropped": null}` when nothing waits; naming a capture that does not wait exits with code 1 |
| `retry --list`, `retry NAME --drop` (or `retry --drop --yes`) | The failed captures, newest first (`name`, `path`, `step`, `preview`, `meta` with `stage` and project, and `kind`, here `audio`, `transcript` or `items`), or the file discarded (`dropped` and that `kind`) |
| `import DIR` | `imported` (`file` and the inbox capture `entry` it became), `nothing_heard` (files recorded as imported with no words), `skipped` (`file` and `reason`: still syncing, a symbolic link or too large), `failed` (`file` and `error`; the import then exits with code 1 and tries them again next time) and `already_imported`, how many files an earlier import took |
| `today`, `triage`, `findings`, `status`, `digest`, `standup`, `context` | The same information as the normal output. In `status`, `ready` is the number shown as open and `stale` the number shown as untouched. `inbox` counts queued captures and `failed_captures` failed ones. `recording` is the hotkey recording in progress ([status bars](integrations.md#show-the-recording-in-a-status-bar)) |
| `pause`, `resume` | The note saved (`paused`), or the note (`pause`, `null` without one) with the `tasks` you had started and what changed `since` |
| `perf` | A `summary` and matching `records`, newest first. An empty selection has zero runs and an empty array |
| `ask` | The question, its scope, the answer as Markdown, and counts of what was sent and what is in scope. `sources` lists the tasks and findings the answer cites (`ref`, `uuid`, `kind`, `description`, and `project`, `due`, `date` and `annotations` when set); `unverified_references`, present only when there are any, lists references that match nothing sent, which the answer marks `(unverified)`. `retrieval` says how the tasks sent were chosen: `everything` (all fitted), `keywords` or `embeddings` ([by meaning](daily-use.md#search-by-meaning)); `retrieval_note`, present only then, says why semantic search set up in `llm.embedding_model` was not used |
| `doctor` | Every check, as with `--all`. `all_passed` is true when no check failed. Each entry in `checks` gives its `name`, `status` (`pass`, `warn`, `fail` or `skip`), `detail`, `required` (false for a server you have not set up, the microphone without voice capture, and the optional rows) and `next_steps`: one `{"text", "command"}` per problem, where `command` can be `null`. Three names differ from the screen: `ASR endpoint` is the speech server, `LLM + JSON` the language model and `Captures to retry` waiting captures |
| `config get`, `config get SETTING` | Every setting, as with `--all`, or one. `setting` is its name and `value` the value in effect as text, `null` for one without a value and for a key. `set` says whether it has a value, a default included. `hidden` marks a key that is set but not shown. `overridden_by` names the environment variable that sets it, or is `null` |
| `config set`, `config unset`, `config path` | The `setting`, the `result` (`set`, `unset` or `not set`), the file's `path`, the key settings `cleared` because the server moved, and `overridden_by`; or the file's `path` and whether it `exists` |
| `trust` | The `.taskvoice.toml` (`file`), the `decision` and the settings it covers. With nothing to approve, `status` is `nothing_to_approve` instead, and `exists` says whether there is a file. `trust --list` gives each `file` with `decision`, `decided_at` and `current` (such as `unchanged` or `changed`), `trust --revoke` the `file` and whether a decision was `revoked` |
| `toggle` | Whether the press `started` or `stopped` a recording, and the worker's process ID (`pid`). With `--start` the `action` can also be `already_recording`; with `--stop`, `not_recording`, with `pid` `null` |
| `spellings`, `spellings add`, `spellings remove` | The list (`enabled`, the current `project` and `spellings`, each with `spelling`, `added_at`, `applies_here`, and `heard` and `project` when set), the spelling remembered, or the number `removed` |
| `meeting`, `meeting reprocess` | The meeting (including the transcript), the Markdown path and the receipt as `committed_batch`, which can be `null` even on success; with `--section`, also `section`, the name of the section written again |
| `meeting list`, `meeting show`, `meeting delete` | The list, a single meeting including its transcript, or the deletion result |
| `meeting share` | The meeting `id`, the shareable copy as `markdown`, and the `path` written, or `null` without `-o` |

`--json` changes nothing for `init`, `install`, `mcp`, `harvest`, `try`, `completions` and `man`. A command's `--help` lists only the global options it uses.

<a name="the-committed-batch"></a>

### The receipt

Captures, `add`, `note` and `done` print what they saved. Use the fields below and treat any others as informational.

| Field | Meaning |
| --- | --- |
| `batch_id` | Identifies this change. One `undo` takes back all its items |
| `project` | The default project of its items, or `null` for no project. Single items can name their own |
| `items` | The saved items, in the order they were saved |
| `items[].kind` | `todo`, `finding`, `complete`, `update`, `annotate`, `start` or `stop` |
| `items[].id` | The task's number after the save, as `task list` shows it next, or `null` for findings or when unknown. When a task was completed, Taskwarrior has already renumbered the open tasks, and the completed one keeps the number it had. Numbers change later |
| `items[].uuid` | The task's UUID, or `null` if Taskwarrior did not report one (with an item-level `warning`). Use it to refer to the task later |
| `items[].description` | The new task's or finding’s text, or for a change, the target task's description |
| `undo_available` | Whether `undo` can take back every item. If false, inspect the item warnings before taking further action |
| `warnings` | A list of messages, present only when there is something to report. A proposal that could not be saved is named here (`Left out: …`) while the others are saved |

<details>
<summary>Example receipt for a direct write</summary>

The following command creates a task immediately. This example output from the `paper` sandbox includes the fields used above.

```bash
taskvoice add "Send draft" --due tomorrow --json
```

```json
{
  "batch_id": "ace566e1-4c5c-461e-a65f-0a95f6a45296",
  "project": "paper",
  "items": [
    {
      "kind": "todo",
      "id": 5,
      "uuid": "247fe279-d91d-464c-914c-09f122834e7e",
      "description": "Send draft"
    }
  ],
  "undo_available": true
}
```

</details>

### Preview a capture

`--dry-run` on `text`, `record --file` and `retry` runs the capture up to Review, then prints the proposals on stdout and stops. It writes nothing: no Taskwarrior change, no undo entry, no Markdown mirror and nothing in the inbox. A failed capture you preview keeps waiting. It needs no terminal and ignores `--yes`.

The proposals are checked as for a save, and each change names the open task it acts on. Without `--json` the items read as in [plain Review](keys.md#plain-mode), each followed by its `task` commands.

```bash
taskvoice text --dry-run --json "Send the draft by Thursday, the tokenizer test is done"
```

| Field | Meaning |
| --- | --- |
| `dry_run` | Always `true` |
| `project` | The capture's default project, or `null` for no project |
| `items` | The proposals in the order they would be saved, in the same shape as [saved items](undo-and-retry.md#what-retry-picks-up) once checked: dates are complete and targets are UUIDs |
| `items[].task` | For a change, the open task it acts on (`id`, `uuid`, `description`), otherwise `null` |
| `items[].commands` | The change as `task` commands, to read rather than to run: taskvoice stores text, tags and projects exactly, while Taskwarrior's command line alters some of them (`\t` becomes a tab) |
| `transcript_attached` | Whether the transcript would be attached to each new task |
| `warnings` | A list of messages, such as a proposal that was left out or words that could not be sorted into tasks, present only when there is something to report |

### When a capture fails

With `--json`, a capture (`taskvoice`, `record`, `text`, `inbox`, `retry`) that cannot be saved completely prints one JSON document on stdout and exits with code 1. It holds the fields of the [receipt](#the-receipt) for the items that were saved. When nothing was saved, `items` is empty and `batch_id` is `null`. An `error` object describes the rest.

With `--yes`, the words must first be sorted into tasks. When the language model cannot be reached, refuses the key, answers too late or sends an unusable reply, and also when it finds no task or finding in the words, nothing is saved. The document then has stage `llm`, and the words wait in the inbox. `--allow-fallback` saves the words as one task instead: the command exits with code 0, and `warnings` says why. See [Capture and review](capture.md#when-the-llm-cannot-structure-a-capture).

| Field of `error` | Meaning |
| --- | --- |
| `stage` | `commit` (Taskwarrior saved nothing), `commit_partial` (some items were saved), `commit_uncertain` (one write has an unknown outcome), or `llm` (the words could not be sorted into tasks, so nothing was saved) |
| `reason` | Why it failed, in Taskwarrior's words where it gave any. Never empty |
| `not_committed` | The items that were not saved, in the same shape as [saved items](undo-and-retry.md#what-retry-picks-up) |
| `uncertain` | A list with the item whose write may or may not have happened. [Check it](undo-and-retry.md#if-a-write-might-have-succeeded) before repeating it |
| `saved_for_retry` | The file that waits in the inbox, or `null` when there is none |
| `retry_command` | A command that tries exactly that capture again, such as `taskvoice retry 20261221-101500-000-abcdef.items.json`, or `null`. `taskvoice inbox` takes the same name |
| `check` | Evidence to compare with Taskwarrior for an uncertain write, or `null` |

`meeting --json` prints its usual document, with what was saved in `committed_batch` and the same `error` object beside it. When the summary fails with `--yes`, the stage is `llm`: the transcript and note are saved, and `retry_command` is `taskvoice meeting reprocess ID`. The command exits with code 1 unless you pass `--allow-fallback`.

### Undo results

`undo --dry-run --json` checks the current tasks without changing them. It puts the receipt under `batch`, with `dry_run: true`. Read `reversals` in the same order as `batch.items`. A status of `ready` means the item can be reversed. The `id` of an item is the number its task has now, or `null` when it is not open. A `conflict` or `skipped` status includes a `reason`. An item can also be `already_reverted`, or `dropped` with `--skip-conflicts`. When there is no history, `batch` is `null`.

`undo --json` returns `items` and `reversals` at the top level, or `{"undone": null}` for empty history. Look for `reverted` to count changes made by this run. `complete` is `true` when no part of the change was left. If a conflict or failed command interrupts undo, it still prints this result with `complete` set to `false` and exits with code 1. Check the error on stderr and preview again before retrying. A `warnings` array lists reversals Taskwarrior saved but reported an error for.

## Exit codes

| Code | When |
| --- | --- |
| 0 | Success. Also when you discard in Review, answer no to a question such as `Save 3 items? [Y/n/e]`, or record only silence ("Nothing heard"), and for a `--dry-run` preview |
| 1 | Any error. Also a command that would have to ask but cannot ([Running without a terminal](#running-without-a-terminal)), a capture or meeting with `--yes` that could not be sorted into tasks (without `--allow-fallback`), a capture you kept for later on the failure screen, a failed `doctor` check, and an interactive command stopped by a signal or by closing its terminal (see below) |
| 2 | A command line that taskvoice cannot run: an unknown flag, value or date, flags that exclude each other (`-p` with `--no-project`), or a flag the command does not use (`ask -i`). Also `install` without a target, which lists the targets, words where a command belongs (`taskvoice send the draft`; a terminal offers to capture them with `text`), and an empty `TASKVOICE_CONFIG` |

### Signals

- SIGTERM, SIGHUP (for example, closing the terminal), and SIGINT (<kbd>Ctrl</kbd>+<kbd>C</kbd>) stop watched commands cleanly, including `taskvoice`, `record`, `text`, `inbox`, `import`, `meeting`, `ask`, `add`, `note`, `done`, `undo`, `today`, `triage`, `doctor`, and `init`. If stopped before completing, the command exits with code 1. A late signal after a receipt or answer has been delivered does not turn success into an error. A capture interrupted before it was saved, spoken or typed, waits in `taskvoice inbox`. If a write may already have started, [check Taskwarrior before trying again](undo-and-retry.md#if-a-write-might-have-succeeded). This also applies if stdout closes before a receipt is delivered.
- Closing the terminal counts as SIGHUP even when no signal arrives (for example, when it was not the process's controlling terminal). An interactive screen notices it within a fraction of a second.
- `taskvoice mcp` treats SIGTERM, SIGHUP, and SIGINT as a normal shutdown and exits with code 0.
- Other read-only and snippet commands, such as `status`, `findings`, `context`, or `install`, are simply terminated by the signal.

## Timings

`--timings` prints a breakdown of where the time went on stderr, so it never mixes with results on stdout. [Troubleshooting](troubleshooting.md) shows an example, explains when it is printed, and covers `taskvoice perf` for trends across many runs.

`taskvoice perf` applies `--since` first and then takes the newest matching runs. The summary, chart and JSON use that selection. The chart shows its values from oldest to newest. Use `--last 0` for every matching run.

Next: [Configuration reference](configuration.md) · [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md)
