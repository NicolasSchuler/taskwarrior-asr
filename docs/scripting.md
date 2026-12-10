# Scripting, JSON output and exit codes

For scripters and automation authors: run taskvoice without a terminal, read its JSON output, and handle its exit codes.

## Output modes

- `--plain` turns off animations and color and gives line-oriented output. On a terminal, Review becomes a `Commit? [Y/n]` prompt ([Keyboard reference](keys.md)).
- `NO_COLOR` set to any value turns off color. `--json` does too.
- Color is only used on streams that are terminals, so piped output never contains escape codes.
- `today` and `triage` print a plain list instead of their interactive view when stdout is not a terminal, and with `--plain`.

## Input from stdin

- `taskvoice text` reads its input from stdin when you give no text and stdin is piped. `add` and `note` do the same ([Daily commands](daily-use.md)).
- `taskvoice meeting --transcript -` reads a meeting transcript from stdin ([Record and summarize meetings](meetings.md)).

```bash
echo "fix the flaky test" | taskvoice text --yes
```

## Running without a terminal

Review needs a terminal on both stdin and stderr; stdout may be redirected. Without one (pipes, cron, CI, scripts), or with `--json`:

- `taskvoice`, `record`, `text` and `retry` refuse to run unless you pass `--yes`. They refuse before recording or contacting a server, so nothing is wasted. Retrying a saved spoken question needs no `--yes`, because it commits nothing.
- `retry --drop` without a `NAME` asks for confirmation, so without a terminal or with `--json` it needs `--yes` (or a `NAME` from `retry --list`).
- `meeting` does not check up front. It records or transcribes, saves the summary, and then refuses to commit the tasks. Pass `--yes`, or `--no-tasks` to skip the tasks.
- `meeting delete` asks for confirmation, so it needs `--yes` when it cannot prompt.
- `done` with a query that matches several tasks fails unless you pass `--first`.

`--yes` means "never ask". It commits proposed items without review ([Captures without review](capture.md#captures-without-review)), drops the newest saved capture or deletes a meeting without confirmation, and makes an ambiguous `done` fail instead of prompting.

Without `--yes`, a capture refuses like this:

```bash
taskvoice text "email the reviewers by Friday" </dev/null
```

```text
error: refusing to structure the text: there is no terminal to review on (stdin or stderr is not a terminal), so the proposed items could not be confirmed (pass --yes to commit them without review)
  hint: pass `-y` / `--yes` when invoking taskvoice non-interactively
```

## Output streams and errors

- Results go to stdout: lists, receipts, answers and JSON.
- Errors, warnings, progress and the interactive screens go to stderr, so redirecting stdout captures only the results. A capture stays interactive with its stdout redirected.
- An error prints as an `error:` line, then any number of `caused by:` lines, then at most one `hint:` line, and the command exits with code 1. A usage error (a wrong flag) prints the command's usage instead and exits with code 2.
- With `--json`, taskvoice leaves its progress output and most warnings off stderr; errors still go there.
- Under `--overlay`, an error also sends a notification and keeps the Kitty overlay open until you press a key ([Hotkey, Kitty and shell](integrations.md)).

## JSON output

`--json` prints JSON on stdout for these commands:

| Commands | What the JSON holds |
| --- | --- |
| `taskvoice`, `record`, `text`, `retry` (all with `--yes`), `add`, `note`, `done` | The committed batch (see below). A silent recording writes nothing to stdout (exit code 0). On `retry`, an empty queue prints `{"retried": null}`, and retrying a saved spoken question prints the `ask` shape |
| `undo` | The reverted batch. `undo --dry-run` returns `{"dry_run": true, "batch": …}` |
| `retry --list`, `retry NAME --drop` (or `retry --drop --yes`) | The saved captures with their stage and project; the dropped capture |
| `today`, `triage`, `findings`, `status`, `digest`, `perf`, `context` | The same information as the normal output |
| `ask` | The question, its scope, the answer as Markdown, and counts |
| `doctor` | Each check with its name, status (`pass`, `warn` or `fail`) and detail |
| `toggle` | Whether the press started or stopped a recording, and the worker's process ID |
| `meeting`, `meeting reprocess` | The meeting, the path of its Markdown file and any committed batch |
| `meeting list`, `meeting show`, `meeting delete` | The meetings; one meeting; what was deleted |

`--json` changes nothing for `init`, `install` and `mcp`.

### The committed batch

Captures, `add`, `note` and `done` print the batch they committed. Rely on these fields; treat any others as informational:

| Field | Meaning |
| --- | --- |
| `batch_id` | Identifies the batch; `undo` shows its beginning |
| `project` | The batch's default project, or `null` for global; single items can name their own |
| `items` | The committed items, in commit order |
| `items[].kind` | `todo`, `finding`, `complete`, `update`, `annotate`, `start` or `stop` |
| `items[].id` | The task's working ID at commit time; `null` for findings or when unknown. IDs change later |
| `items[].uuid` | The task's UUID, or `null` if Taskwarrior did not report one (with an item-level `warning`); use it to refer to the task later |
| `items[].description` | The new task's or finding's text; for a change, the target task's description |
| `warnings` | A list of messages (such as recording, Taskwarrior read, LLM fallback or cleanup warnings), present only when there is something to report |

```bash
taskvoice text --yes --json "the tokenizer test is fixed. LoRA rank 16 matched full fine-tuning. remind me to submit the camera-ready by Friday"
```

Example output, trimmed to the fields above:

```json
{
  "batch_id": "1b32fe4c-13b5-4ba3-b070-7fcbc9a367ee",
  "project": "paper",
  "items": [
    {
      "kind": "complete",
      "id": 1,
      "uuid": "da5eb90f-9251-4db1-baa5-a1aba43916d6",
      "description": "Fix the tokenizer test"
    },
    {
      "kind": "finding",
      "id": null,
      "uuid": "7fc91e4e-b004-41dd-b630-165bfb41c94e",
      "description": "LoRA rank 16 matched full fine-tuning"
    },
    {
      "kind": "todo",
      "id": 5,
      "uuid": "29780ba2-4d67-47d1-a11c-befb5f0687d7",
      "description": "Submit camera-ready by Friday"
    }
  ]
}
```

## Exit codes

| Code | When |
| --- | --- |
| 0 | Success. Also when you discard in the full-screen UI or answer no at the `Commit? [Y/n]` prompt, and when a recording is dropped as silent ("Nothing heard") |
| 1 | Any error, including a refusal to commit without `--yes` and a failing `doctor` check. Also an interactive command stopped by SIGTERM or SIGHUP (see below) |
| 2 | Invalid flags or flag combinations, for example `-p` together with `--no-project`, `-i` on a command that does not use it (such as `ask` or `digest`), `--file` before a command other than `record` (`taskvoice --file memo.wav status`), or a `TASKVOICE_DOCTOR_SKIP_MIC` value other than `true` or `false` |

### Signals

- SIGTERM and SIGHUP (for example, closing the terminal) stop the interactive commands cleanly: `taskvoice`, `record`, `text`, `retry`, `meeting`, `ask`, `today`, `triage` and `doctor`. The command exits with code 1. A microphone capture in progress is saved for `taskvoice retry` ([When something fails](undo-and-retry.md#when-something-fails)).
- `taskvoice mcp` treats SIGTERM and SIGHUP as a normal shutdown and exits with code 0.
- Other commands, such as `add`, `note`, `done` or `status`, are simply terminated by the signal.
- Outside the full-screen UI (with `--plain`, with `--json`, or without a terminal), <kbd>Ctrl</kbd>+<kbd>C</kbd> is an ordinary interrupt that ends the process; most shells then report 130.

## Timings

`--timings` prints a breakdown of where the time went on stderr, so it never mixes with results on stdout. [Troubleshooting](troubleshooting.md) shows an example, explains when it is printed, and covers `taskvoice perf` for trends across many runs.

Next: [Configuration reference](configuration.md) · [Capture and review](capture.md) · [Troubleshooting](troubleshooting.md)
