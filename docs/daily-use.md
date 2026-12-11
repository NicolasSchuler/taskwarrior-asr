# Daily commands

For anyone who uses taskvoice every day: add, complete and search tasks and findings without the LLM, plan your day, ask questions about your work, and check where a project stands.

All of these commands work on the project of the Git repository you are in. [How the project is chosen](projects.md#how-the-project-is-chosen) explains the details and how to override it.

## Quick commands, no AI needed

`add`, `note` and `done` change Taskwarrior directly. They need no speech-to-text or LLM server.

```bash
taskvoice add "Run ablation" --due +3d --priority H -t gpu
taskvoice add "Renew passport" --global --due 2027-01-15
taskvoice add "Review PR" --wait tomorrow
taskvoice note "LoRA r=16 matched full fine-tuning" -t lora
echo "fix the flaky test" | taskvoice add
```

Output of the first and fourth command, in a sandbox repository named `paper`:

```text
✓ #5  Run ablation  proj:paper · due:Sun Dec 13 · in 3d · P:H
  undo: taskvoice undo
◆ logged (+finding)  LoRA r=16 matched full fine-tuning  proj:paper
  undo: taskvoice undo
```

`add` creates a task in the current project:

- `--due` and `--wait` take words such as `today`, `tomorrow`, `+3d` or `+2w`, or an ISO date such as `2027-01-15`. Run `taskvoice add --help` for every accepted form.
- `--wait` hides the task until that date.
- `--priority` takes `H`, `M` or `L`.
- `-t TAG` adds a tag. Repeat it for more tags.
- `--global` files the task without a project, even inside a repository.

`note` logs a finding, a note worth keeping:

- It is stored as a completed task tagged `+finding` (set the tag with `behavior.finding_tag`).
- Inside a repository it also gets a `git: BRANCH@COMMIT` annotation. Turn that off with `behavior.attach_git_context = false`.
- `-t` and `--global` work as for `add`.

Both commands read the text from stdin when you pipe something in and give no text on the command line.

### Complete a task with `done`

```bash
taskvoice done TASK_ID
taskvoice done flaky test
taskvoice done flaky --first
```

`TASK_ID` is the number Taskwarrior shows for the task (with or without a leading `#`), or its UUID.

- By ID or UUID, `done` completes that task, whichever project it belongs to. A number on its own must be a valid positive task ID, even with `--first`.
- By words, `done` searches the open tasks of the current project and ranks them by how well they match. Add `--all` to search every project; outside a repository it searches every project anyway.
  - One match: it is completed.
  - Several matches on a terminal: taskvoice lists the best matches with numbers, and you type the number of the one to complete. <kbd>Enter</kbd> on its own cancels.
  - Several matches without a terminal, or with `--json` or `--yes`: the command lists the matches and fails with exit code 1. Add `--first` to complete the top match instead.

Output of `taskvoice done the` run from a script after the commands above, where five tasks match:

```text
  #1  Fix the tokenizer test
  #2  Write the related-work section
  #3  Rerun the baseline on the new data split
  #4  Email the co-authors about the deadline
  #8  fix the flaky test
error: ambiguous query `the` matched 5 tasks; pass a task ID, or --first to complete the top match
```

Use `taskvoice undo --dry-run` to check the newest recorded change across all projects. If a receipt says undo is unavailable, the change reached Taskwarrior but the newest recorded change may be an earlier one. See [Undo changes and recover failed captures](undo-and-retry.md).

## Plan your day

```bash
taskvoice today
taskvoice triage
taskvoice triage --stale-days 30
```

- `today` (alias `focus`) lists the project's open tasks: active ones first, then overdue ones, then the rest by urgency. Waiting tasks are hidden and only counted.
  - Single keys start or stop, complete, defer by a week, annotate or delete the selected task.
  - The selection follows the task when its position changes, for example when you start it.
- `triage` shows one card per stale task. A task is stale when it is open, not started, not waiting, and has not changed for 14 days. `--stale-days N` changes that threshold.
  - Single keys complete, defer by a week or a month, raise the priority to H, keep or delete the task.
- Deleting asks first: press <kbd>x</kbd>, then <kbd>y</kbd>. `today` and `triage` are the only commands that delete tasks.
- Completing a task leaves its annotations alone. In `today`, press <kbd>a</kbd> to add a note.
- Each recorded change is its own undo step. Keeping a task with <kbd>k</kbd> makes no change.
- If the selected task does not fit, enlarge the terminal or press <kbd>q</kbd> to quit. Task actions are disabled until you can see the selection.
- With `--plain`, or when the output goes to a pipe or a file, both print a plain list instead of the interactive view.

All keys are listed in the [Keyboard reference](keys.md).

Output of `taskvoice today` with the output redirected, in the same sandbox:

```text
◆ taskvoice today [paper] · 6 ready · 1 waiting

    #5   Run ablation  due:Sun Dec 13 · in 3d P:H #gpu
    #1   Fix the tokenizer test
    #2   Write the related-work section
    #3   Rerun the baseline on the new data split
    #4   Email the co-authors about the deadline
    #8   fix the flaky test
```

## Search findings

```bash
taskvoice findings
taskvoice findings lora -v
taskvoice findings --tag lora
```

- `findings` (alias `notes`) lists the project's findings, newest first.
- Words after the command must all appear in a finding's description, tags or annotations. Very short and very common words are ignored.
- `--tag TAG` keeps only findings with that tag.
- `-v` also shows annotations such as `git:`, `transcript:` and `meeting:`.
- `-n N` shows at most N findings (default 25).
- Findings are stored as completed tasks, so they never show up in `task list`. In Taskwarrior itself, run `task +finding completed` (use your own tag if you changed `behavior.finding_tag`).

Output of `taskvoice findings lora -v`:

```text
◆ Findings (+finding) [paper] · 1 entry

  2026-12-10  LoRA r=16 matched full fine-tuning  #lora
    ↳ git: master@333d40a
```

## Ask questions

```bash
taskvoice ask "what did I decide about the tokenizer?"
taskvoice ask
taskvoice ask --all --file QUESTION_AUDIO
```

`QUESTION_AUDIO` is the path to a recording of your question, in any format your speech-to-text server accepts.

- Give a typed question or an audio file. With neither, `ask` records from the microphone until you press <kbd>Enter</kbd>.
- The LLM answers from your question and a selection of the project's open tasks, recently completed tasks and findings, with their annotations. When there are many, the ones that best match the words of your question are sent.
- `--all` asks across every project. [Privacy and your data](privacy.md) lists exactly what is sent.
- `ask` only reads. It never changes a task.
- If a question recorded from the microphone cannot be transcribed, it is saved for `taskvoice retry`; see [Undo changes and recover failed captures](undo-and-retry.md).

Output from a sandbox, trimmed. On a terminal taskvoice renders the Markdown; piped to another command, as here, it prints it as is:

```text
**Decision on the tokenizer** (from the logged finding in `paper`, logged `2026-12-10`):

- ✅ **Keep the old tokenizer for the camera-ready version** — the new tokenizer was rejected because it **costs two points of accuracy**.
```

## Status and digest

```bash
taskvoice status
taskvoice status --oneline --cooldown 60m
taskvoice digest --since 7 --summarize
```

- `status` counts the project's active, overdue, ready, stale and waiting tasks. It also reminds you when captures are waiting in `taskvoice retry`.
  - Stale means not changed for 14 days, here and in `digest`. `triage --stale-days` does not change that.
- `--oneline` prints a single line for a shell prompt or `cd` hook; see [Hotkey, Kitty and shell](integrations.md).
- `--cooldown` prints nothing when `status` already ran for this project within that time. It takes `30s`, `60m`, `2h`, or a number of minutes.
  - With `--oneline` and a cooldown, it also prints nothing when no task is active, overdue or ready and no capture waits in `retry`.
- `digest` prints Markdown with the tasks completed and findings logged in the last `--since` days (default 7), plus counts.
- `--summarize` adds a short summary written by the LLM. If the LLM cannot be reached, you still get the digest, with a warning instead of the summary.

Output of `taskvoice status` and `taskvoice status --oneline`, in the same sandbox:

```text
◆ taskvoice status [paper]
  active:  0
  overdue: 0
  ready:   6
  stale:   0 (≥14d untouched)
  waiting: 1
[paper] 6 ready · 1 waiting
```

## Scope and servers

- `--all` covers every project for `today`, `triage`, `findings`, `digest` and `context`. (`context` prints a brief for coding agents; see [Share tasks with your coding agent](coding-agents.md).)
- Outside a Git repository, or with `--no-project`, these commands show every project anyway.
- If taskvoice cannot derive a project from a Git repository name, choose one with `-p PROJECT` or set `project` in `.taskvoice.toml`. Scoped reads and changes to existing tasks require a resolved project or an explicit choice to work across projects.
- These commands work without a speech-to-text or LLM server: `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `digest` without `--summarize`, `context`, `undo`, `perf`, `retry --list` and `retry --drop`, `meeting list`, `meeting show` and `meeting delete`, `install` and `mcp`.

Next: [Record and summarize meetings](meetings.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Keyboard reference](keys.md)
