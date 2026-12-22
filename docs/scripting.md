# Scripting, JSON output and exit codes

Use this guide to run taskvoice in a script, read its receipts and handle errors without duplicating a write.

[Noninteractive use](#running-without-a-terminal) · [JSON](#json-output) · [Receipts](#the-committed-batch) · [Exit codes](#exit-codes)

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

> **`--json` controls output.** Direct writes such as `add` still happen immediately. `--yes` skips Review for captures. If a command stops before delivering a receipt, [inspect Taskwarrior before retrying](undo-and-retry.md#if-a-write-might-have-succeeded).

## Output modes

- `--plain` turns off animations and color and gives line-oriented output. On a terminal, Review becomes a `Commit? [Y/n/e]` prompt ([Keyboard reference](keys.md#plain-mode)). `ui.plain = true` in the config file, or `TASKVOICE_PLAIN=1`, makes it permanent.
- `NO_COLOR` set to any value turns off color. `--json` does too.
- Color is only used on streams that are terminals, so piped output never contains escape codes.
- Color uses the terminal's default text color and its 16 standard colors, so it follows the terminal's light or dark theme. Colored accents are never bold, so terminals that show bold text in bright colors keep them readable on a light background, and warnings color only their `⚠`.
- `today` and `triage` print a plain list instead of their interactive view when stdout is not a terminal, and with `--plain`.

## Input from stdin

- `taskvoice text` reads its input from stdin when you give no text and stdin is piped. `add` and `note` do the same ([Daily commands](daily-use.md)).
- `taskvoice meeting --transcript -` reads a meeting transcript from stdin ([Record and summarize meetings](meetings.md)).

To process piped text with a language model, use `--yes` only when you intend to write the proposed changes automatically.

```bash
printf '%s\n' "Send the draft tomorrow." | taskvoice text --yes --json
```

## Running without a terminal

Review needs a terminal on both stdin and stderr. You can redirect stdout. Without an interactive terminal, or with `--json`, the following rules apply.

- `taskvoice`, `record`, `text` and `retry` refuse to run unless you pass `--yes`, or `--dry-run` to [preview the proposals](#preview-a-capture). They refuse before recording or contacting a server, so nothing is wasted. Retrying a saved spoken question needs no `--yes`, because it commits nothing.
- `retry --drop` without a `NAME` asks for confirmation, so without a terminal or with `--json` it needs `--yes` (or a `NAME` from `retry --list`).
- `meeting` checks after saving its summary. If proposals still need Review, it refuses to commit them. For [meeting scripts](meetings.md#from-scripts), choose `--no-tasks` for notes alone or `--yes` for automatic writes.
- `meeting delete` and `meeting share -o PATH` ask for confirmation, so they need `--yes` when they cannot prompt.
- `done` with a query that matches several tasks fails unless you pass `--first`.

<details>
<summary>See the error for a capture without a terminal</summary>

```bash
taskvoice text "Email the reviewers" </dev/null
```

```text
error: refusing to structure the text: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to commit them without review)
  hint: pass `-y` / `--yes` when invoking taskvoice non-interactively
```

</details>

## Output streams and errors

- Lists, receipts, answers and JSON go to stdout.
- Errors, warnings, progress and the interactive screens go to stderr, so redirecting stdout captures only the results. A capture stays interactive with its stdout redirected.
- An error prints as an `error:` line, then any number of `caused by:` lines, then at most one `hint:` line, and the command exits with code 1. A usage error (a wrong flag) prints the command's usage instead and exits with code 2.
- With `--json`, taskvoice leaves its progress output and most warnings off stderr. Errors still go there.
- When the reader of stdout stops early, as `head` does in `taskvoice findings | head -3`, taskvoice prints no error. A command that only prints (`findings`, `status`, `context`, `completions`, ...) exits with code 0. One that changes tasks or holds a screen exits with code 1; if a change was already saved, it says so on stderr, because the receipt was its only record (see [Signals](#signals)).
- Under `--overlay`, an error also sends a notification and keeps the Kitty overlay open until you press a key ([Hotkey, terminals and shell](integrations.md)).

## JSON output

The JSON shape depends on the command. Check the exit code and whether stdout is empty before parsing. Control characters inside strings, DEL and the C1 range included, are written as `\u00XX` escapes, so the JSON is safe to show in a terminal and parses to the same text. A capture that fails after `--yes` prints a [failure document](#when-a-capture-fails) and still exits with code 1. This includes a capture that the LLM could not structure ([stage `llm`](#when-a-capture-fails)).

| Commands | What the JSON holds |
| --- | --- |
| `taskvoice`, `record`, `text`, `retry` (all with `--yes`), `add`, `note`, `done` | The committed batch (see below). A silent recording writes nothing to stdout (exit code 0). On `retry`, an empty queue prints `{"retried": null}`, and retrying a saved spoken question prints the `ask` shape |
| `text`, `record --file`, `retry` (all with `--dry-run`) | The [proposals](#preview-a-capture), with `dry_run: true` |
| `undo` | The reverted batch with a `reversals` array. The preview places the batch under `batch` and includes `dry_run: true` |
| `retry --list`, `retry NAME --drop` (or `retry --drop --yes`) | The saved captures (`kind`, `path`, `name`, `step` (the failed step in words), `preview` (the start of the words, `null` for audio) and `meta` with `stage` and project), or the dropped capture |
| `inbox --list` (or `inbox --json`), `inbox NAME --drop` | The [inbox](capture.md#review-captures-later-the-inbox) captures, oldest first (`name`, `path`, `captured_at`, `project`, `source`, `source_file`, `proposals` (`null` while not structured), `preview` and `error` when one cannot be read), or the dropped capture. Opening a capture needs a terminal and refuses `--yes` |
| `import DIR` | `imported` (`file` and the inbox capture `entry` it became), `nothing_heard` (files recorded as imported with no words), `skipped` (`file` and `reason`: still syncing, a symbolic link or too large), `failed` (`file` and `error`; the import then exits with code 1 and tries them again next time) and `already_imported`, how many files an earlier import took |
| `today`, `triage`, `findings`, `status`, `digest`, `standup`, `context` | The same information as the normal output. `status` adds `recording`, the hotkey recording in progress ([status bars](integrations.md#show-the-recording-in-a-status-bar)), and `inbox`, how many captures wait in [the inbox](capture.md#review-captures-later-the-inbox) |
| `perf` | A `summary` and matching `records`, newest first. An empty selection has zero runs and an empty array |
| `ask` | The question, its scope, the answer as Markdown, and counts of what was sent and what is in scope. `sources` lists the tasks and findings the answer cites (`ref`, `uuid`, `kind`, `description`, and `project`, `due`, `date` and `annotations` when set); `unverified_references`, present only when there are any, lists references that match nothing sent, which the answer marks `(unverified)`. `retrieval` says how the tasks sent were chosen: `everything` (all fitted), `keywords` or `embeddings` ([by meaning](daily-use.md#search-by-meaning)); `retrieval_note`, present only then, says why semantic search set up in `llm.embedding_model` was not used |
| `doctor` | `all_passed` is true when no check failed. Each entry in `checks` gives its `name`, `status` (`pass`, `warn`, `fail` or `skip`), `detail`, `required` (false for a server you have not set up, the microphone without voice capture, and the optional rows) and `next_steps`: one `{"text", "command"}` per problem, where `command` can be `null` |
| `toggle` | Whether the press `started` or `stopped` a recording, and the worker's process ID (`pid`). With `--start` the `action` can also be `already_recording`; with `--stop`, `not_recording`, with `pid` `null`. `--inbox` queues the capture in the inbox instead of writing it |
| `spellings`, `spellings add`, `spellings remove` | The list (`enabled`, the current `project` and `spellings`, each with `spelling`, `added_at`, `applies_here`, and `heard` and `project` when set), the spelling remembered, or the number `removed` |
| `meeting`, `meeting reprocess` | The meeting (including the transcript), the Markdown path and `committed_batch`, which can be `null` even on success; with `--section`, also `section`, the name of the section written again |
| `meeting list`, `meeting show`, `meeting delete` | The list, a single meeting including its transcript, or the deletion result |
| `meeting share` | The meeting `id`, the shareable copy as `markdown`, and the `path` written, or `null` without `-o` |

`--json` changes nothing for `init`, `install`, `mcp`, `harvest`, `try`, `completions` and `man`, so their `--help` does not list it. A command's `--help` lists only the global options it uses, but every global option is still accepted everywhere it was before.

### The committed batch

Captures, `add`, `note` and `done` print the batch they committed. Use the fields below and treat any others as informational.

| Field | Meaning |
| --- | --- |
| `batch_id` | Identifies the batch. `undo` shows its beginning |
| `project` | The batch's default project, or `null` for global. Single items can name their own |
| `items` | The committed items, in commit order |
| `items[].kind` | `todo`, `finding`, `complete`, `update`, `annotate`, `start` or `stop` |
| `items[].id` | The task's working ID after the commit, as `task list` shows it next, or `null` for findings or when unknown. When the batch completed or deleted a task, Taskwarrior has already renumbered the open tasks (as its next report would), and a closed task keeps the number it had. IDs change later |
| `items[].uuid` | The task's UUID, or `null` if Taskwarrior did not report one (with an item-level `warning`). Use it to refer to the task later |
| `items[].description` | The new task's or finding’s text, or for a change, the target task's description |
| `undo_available` | Whether the entire batch has recorded undo information. If false, inspect the item warnings before taking further action |
| `warnings` | A list of messages (such as recording, Taskwarrior read, LLM fallback or cleanup warnings), present only when there is something to report |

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

`--dry-run` on `text`, `record --file` and `retry` runs the capture up to Review, then prints the proposals on stdout and stops. It writes nothing: no Taskwarrior change, no undo entry, no Markdown mirror, and no file for `taskvoice retry`. A retried capture stays queued, and `retry` leaves interrupted captures where they are. It needs no terminal and ignores `--yes`.

The proposals are checked as a commit checks them. Each change names the open task it acts on, and a target that is not an open task fails with exit code 1, as `--yes` would. Without `--json` the items read as in [plain Review](keys.md#plain-mode), each followed by its `task` commands.

```bash
taskvoice text --dry-run --json "Send the draft by Thursday, the tokenizer test is done"
```

| Field | Meaning |
| --- | --- |
| `dry_run` | Always `true` |
| `project` | The capture's default project, or `null` for global |
| `items` | The proposals in commit order, in the same shape as [saved items](undo-and-retry.md#what-retry-picks-up) once checked: dates are complete and targets are UUIDs |
| `items[].task` | For a change, the open task it acts on (`id`, `uuid`, `description`), otherwise `null` |
| `items[].commands` | The change as `task` commands, to read rather than to run: a commit stores text, tags and projects exactly, while Taskwarrior's command line alters some of them (`\t` becomes a tab) |
| `transcript_attached` | Whether the transcript would be attached to each new task |
| `warnings` | A list of messages, such as a single-task fallback and the setting that may fix it, present only when there is something to report |

### When a capture fails

With `--json`, a capture (`taskvoice`, `record`, `text`, `retry`) whose commit fails partway prints one JSON document on stdout and exits with code 1. It holds the receipt fields of the [committed batch](#the-committed-batch) for the items that were saved, so `items` is empty when nothing was saved and `batch_id` is then `null`. An `error` object describes the rest.

A `--yes` capture that the LLM could not structure also prints this document, with stage `llm` and nothing saved. It can fail because the LLM is unreachable, rejects the key, times out, or its reply stays unusable. Its words wait for `taskvoice retry`. `--allow-fallback` restores the old behaviour: the words become one task, the command exits with code 0, and `warnings` says why. See [Capture and review](capture.md#when-the-llm-cannot-structure-a-capture).

| Field of `error` | Meaning |
| --- | --- |
| `stage` | `commit` (nothing was saved), `commit_partial` (some items were saved), `commit_uncertain` (one write has an unknown outcome), or `llm` (the LLM could not structure the capture, so nothing was written) |
| `reason` | Why it failed, in Taskwarrior's words where it gave any. Never empty |
| `not_committed` | The items that were not written, in the same shape as [saved items](undo-and-retry.md#what-retry-picks-up) |
| `uncertain` | The item whose write may or may not have happened. [Check it](undo-and-retry.md#if-a-write-might-have-succeeded) before repeating it |
| `saved_for_retry` | The file `taskvoice retry` picks up, or `null` when nothing could be saved |
| `retry_command` | The command that retries exactly that file, such as `taskvoice retry 20261221-101500-000-abcdef.items.json` |
| `check` | Evidence to compare with Taskwarrior for an uncertain write, or `null` |

`meeting --json` prints its usual document with `committed_batch` holding the saved part and the same `error` object beside it. The error also goes to stderr, as for every failure. `meeting --yes` whose summary fails has stage `llm`: the session and note are saved, `retry_command` is its `taskvoice meeting reprocess ID`, and the command exits with code 1 unless you pass `--allow-fallback`.

### Undo results

`undo --dry-run --json` checks the current tasks without changing them. Read `reversals` in the same order as `batch.items`. A status of `ready` means the item can be reversed. The `id` of an item is the number its task has now, or `null` when it is not open. A `conflict` or `skipped` status includes a `reason`. An item can also be `already_reverted`, or `dropped` with `--skip-conflicts`. When there is no history, `batch` is `null`.

`undo --json` returns `items` and `reversals` at the top level, or `{"undone": null}` for empty history. Look for `reverted` to count changes made by this run. `complete` is `true` when nothing was left in undo history. If a conflict or failed command interrupts undo, it still prints this result with `complete` set to `false` and exits with code 1. Check the error on stderr and preview again before retrying. A `warnings` array lists reversals Taskwarrior saved but reported an error for.

## Exit codes

| Code | When |
| --- | --- |
| 0 | Success. Also when you discard in the full-screen UI or answer no at the `Commit? [Y/n/e]` prompt, when a recording is dropped as silent ("Nothing heard"), and for a `--dry-run` preview |
| 1 | Any error, including a refusal to commit without `--yes`, a `--yes` capture or meeting the LLM could not structure (without `--allow-fallback`) and a failing `doctor` check. Also an interactive command stopped by SIGTERM, SIGHUP or SIGINT, or by closing its terminal (see below) |
| 2 | Invalid flags or flag combinations, for example `-p` together with `--no-project`, `record --dry-run` without `--file`, `--clipboard` with `--yes`, `-i` or `--allow-fallback` on a command that does not use it (such as `ask` or `digest`), or `--file` before a command other than `record` (`taskvoice --file memo.wav status`), a negative number for a count (`triage --stale-days -1`: "must be 0 or more"), and words where a command belongs (`taskvoice "send the draft"` or `taskvoice send the draft`, which a terminal offers to capture with `text` instead). Also an empty `TASKVOICE_CONFIG` |

### Signals

- SIGTERM, SIGHUP (for example, closing the terminal), and SIGINT (<kbd>Ctrl</kbd>+<kbd>C</kbd>) stop watched commands cleanly, including `taskvoice`, `record`, `text`, `retry`, `inbox`, `import`, `meeting`, `ask`, `add`, `note`, `done`, `undo`, `today`, `triage`, `doctor`, and `init`. If stopped before completing, the command exits with code 1. A late signal after a commit or answer has already been delivered does not turn success into an error. Before commit, an interrupted microphone capture is saved for `taskvoice retry`. If a write may already have started, [check Taskwarrior before replay](undo-and-retry.md#if-a-write-might-have-succeeded). This also applies if stdout closes before a receipt is delivered.
- Closing the terminal counts as SIGHUP even when no signal arrives (for example, when it was not the process's controlling terminal). An interactive screen notices it within a fraction of a second.
- `taskvoice mcp` treats SIGTERM, SIGHUP, and SIGINT as a normal shutdown and exits with code 0.
- Other read-only and snippet commands, such as `status`, `findings`, `context`, or `install`, are simply terminated by the signal.

## Timings

`--timings` prints a breakdown of where the time went on stderr, so it never mixes with results on stdout. [Troubleshooting](troubleshooting.md) shows an example, explains when it is printed, and covers `taskvoice perf` for trends across many runs.

`taskvoice perf` applies the time window before selecting the most recent matching runs. The summary, chart and JSON use that selection. The chart shows its most recent values from oldest to newest. Use `--last 0` for every matching run. A lookback of `--since 0` starts at the current instant and normally selects no records.

Next: [Configuration reference](configuration.md) · [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md)
