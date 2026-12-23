# Daily commands

Plan your day, finish tasks and look up what you noted along the way.

[Add a task or note](#quick-commands-no-ai-needed) · [Finish a task](#complete-a-task-with-done) · [Plan](#plan-your-day) · [Search](#search-findings) · [Ask](#ask-questions) · [Reports](#status-and-digest) · [Stand-up](#stand-up) · [Pause](#pause-and-resume-a-project)

## Quick commands, no AI needed

`add`, `note` and `done` **save at once**. Check your [project](projects.md#how-the-project-is-chosen) with `taskvoice today --plain` first. For a chance to edit proposals before saving, try [typed capture](capture.md#capture-typed-or-piped-text).

### Add a task

```bash
taskvoice add "Send draft" --due tomorrow --priority H
```

The receipt shows the task's number, project, date, priority and tags. The task appears in [Today](#plan-your-day).

| To do this | Add to the command |
| --- | --- |
| Hide it for a week | `--wait "next week"` or `--wait +1w` |
| Set a deadline | `--due tomorrow`, `--due friday` or `--due +3d` |
| Set high, medium or low priority | `--priority H`, `M` or `L` |
| Add one or more tags | `-t paper -t review` |
| Save without a project | `--global` |

Run `taskvoice add --help` for all date formats, including calendar dates.

### Save a note

```bash
taskvoice note "Editor needs a PDF"
```

The receipt says `logged`. This **finding** is stored as a completed task tagged `+finding` by default. It stays out of your open tasks. [Find it again](#search-findings) by searching for `editor`.

Inside a repository, `note` attaches the branch and commit as `git: BRANCH@COMMIT`. A note [without a project](projects.md#turn-it-off) does not get them. To change the tag or switch this off, see `behavior.finding_tag` and `behavior.attach_git_context` in [the settings reference](configuration.md#all-settings).

To point a finding to the code it is about, add `--ref` with a file or folder in the repository, optionally with a line or range. Paths are looked up from the current folder, then from the repository root. Repeat `--ref` for up to 10 references.

```bash
taskvoice note "Retries hide the rate limit" --ref src/llm/client.rs:40-52
```

Each one is attached with the commit, such as `ref: src/llm/client.rs:40-52@3f2c1ab`. A path that does not exist, or that leads out of the repository, is refused, and nothing is saved.

Both `note` and `add` accept `-t` and `--global`. To pass text through a pipe, omit the text argument.

### Complete a task with `done`

> **Check the target.** A number or UUID selects a task even if it belongs to another project. Taskwarrior can give a number to another task later, so write down the UUID if you want to keep a reference.

1. Find the task in `taskvoice today --plain` or in Taskwarrior.
2. Replace `TASK_ID` with its current positive number or UUID.

   ```bash
   taskvoice done TASK_ID
   ```

You can also use words, such as `taskvoice done send draft`. A task whose title or tags contain every word is a match; if it is the only one, it is done at once. Words such as "the" or "to" do not count. The search covers open tasks in the current project, or every project with `--all` or outside Git.

If no task contains every word, `done` never guesses. Suppose you type `taskvoice done send invoice` and the closest task is "Send manuscript". In a terminal, `done` shows that task with its project and due date, names the words it found (`send`) and the ones missing (`invoice`), and asks `Complete it? [y/N]`. <kbd>Enter</kbd> completes nothing. With `--yes`, `--first`, `--json` or without a terminal, it completes nothing, lists the closest tasks and exits with code 1; `--json` marks them with `"reason": "weak_match"`.

<details>
<summary>What happens if several tasks match?</summary>

In a terminal, type the number of the task you mean, such as `#5` or `5`, or press <kbd>Enter</kbd> on its own to complete none. Without a terminal, or with `--json` or `--yes`, the command lists the matches and exits with code 1. Adding `--first` completes the best match without asking; it never picks a task that is missing some of the words.

Example output of `taskvoice done test` in a script:

```text
  #5  Fix the flaky test  · paper · due:Mon Dec 28 · in 6d
  #1  Fix the tokenizer test  · paper
error: ambiguous query `test` matched 2 tasks; pass a task ID, or --first to complete the top match
```

For `taskvoice done send invoice --yes`, where only "Send manuscript" shares a word, the output is:

```text
  #6  Send manuscript  · paper · due:Thu Dec 24 · in 2d
    matched: send · missing: invoice
error: no open task contains every word of `send invoice`, so nothing was completed; the closest is #6 "Send manuscript" (missing: invoice). To complete it, run `taskvoice done 6`
```

</details>

To reverse a change, [preview undo](undo-and-retry.md#preview-and-undo) first. If the receipt says undo is unavailable, the preview may show an earlier change.

## Plan your day

### Pick what to work on

```bash
taskvoice today
```

![Today in the paper project groups six open tasks: the active Write the related-work section, then the overdue abstract, then Send draft, due tomorrow with high priority, then three tasks without a date. Enter on Fix the tokenizer test shows its note, The failing case is the empty string. s starts Send draft, which moves to the Active group. d completes Write the related-work section, the line under the heading says Done with u to undo, and u opens the task again.](assets/today.gif)

In this recording, <kbd>Enter</kbd> shows a task's note, <kbd>s</kbd> starts a task, <kbd>d</kbd> completes another and <kbd>u</kbd> takes that back.

Today (alias `focus`) groups your open tasks: **Active**, **Overdue**, **Today**, **Next 7 days**, **Later** and **No date**. Each task is one row with its number, title, date and priority. A task without a date shows how long it has been untouched. The header counts the open and the waiting tasks; waiting ones are not listed.

1. Select a task with <kbd>↑</kbd> or <kbd>↓</kbd>. <kbd>Enter</kbd> shows its details, such as notes and tags.
2. Press <kbd>s</kbd> to start or stop it, <kbd>a</kbd> to add a note, <kbd>w</kbd> to wait a week or <kbd>d</kbd> when it is done. The selection follows a task if it moves.
3. The status line says what happened, such as `✓ Done: Send draft · [u] undo`. Press <kbd>u</kbd> to take it back.
4. Press <kbd>q</kbd> to leave. Every change is saved as you make it, and a line such as `✓ Today: 1 done · 1 started` stays in the terminal.

With `--plain` or in a pipe, `today` prints a list instead.

### Revisit neglected tasks

```bash
taskvoice triage
```

Triage shows one neglected task at a time: open tasks untouched for 14 days or more that are neither started nor waiting. `--stale-days` sets another number of days.

![Triage in the paper project on the first of three tasks, Check related work for 2026 tokenizer papers. The line under the heading says that its priority is now H, with u to undo, and the card stays. Below it is the note that Ana suggested the ACL Anthology search. The keys are n keep, d done, w wait, x delete, q quit and ? more.](assets/triage.png)

1. Decide each task: <kbd>n</kbd> or <kbd>Enter</kbd> keeps it, <kbd>d</kbd> marks it done, <kbd>w</kbd> waits a week, <kbd>W</kbd> 30 days, <kbd>s</kbd> starts it. The next card follows.
2. Optional: change it first with <kbd>p</kbd> (priority), <kbd>e</kbd> (title) or <kbd>a</kbd> (note). The card stays. <kbd>k</kbd> goes back a card.
3. After the last card, press <kbd>Enter</kbd> or <kbd>q</kbd> to leave. A line such as `✓ Triage: 1 done · 2 waiting · 3 kept` says what you did.

In both screens <kbd>x</kbd> deletes a task, but only after you confirm with <kbd>y</kbd>. <kbd>u</kbd> undoes the screen's own last change, and each change is also a step for `taskvoice undo`. <kbd>?</kbd> lists every key, as does the [keyboard reference](keys.md#today).

### Issues from GitHub, GitLab, Jira or Linear

If [bugwarrior](https://github.com/GothenburgBitFactory/bugwarrior) turns your issues into Taskwarrior tasks, taskvoice shows the issue each task came from.

1. Let bugwarrior give the issues the project of your repository (its `project_template` option), and run `bugwarrior pull`, by hand or on a schedule.
2. In `taskvoice today`, press <kbd>Enter</kbd> on a task to see its issue, such as `↗ acme/repo#12`, and the address, which most terminals open with a click. Triage shows it on the card.
3. `taskvoice context` lists the links under each task, and so do the MCP tools for [coding agents](coding-agents.md#read-project-data).

taskvoice only reads the links bugwarrior stores (`githuburl`, `gitlaburl`, `bitbucketurl`, `jiraid` and `jiraurl`, `linearidentifier` and `linearurl`) and never changes them.

## Search findings

```bash
taskvoice findings editor
```

In the `paper` example the result includes the note you saved.

```text
◆ Findings (+finding) [paper] · 1 entry

  2026-12-13  Editor needs a PDF
```

`findings` (alias `notes`) lists the newest entries first. Omit the query to browse. Every search word must appear in the title, project, a tag or a note; letter case is ignored. Words are searched exactly as typed, so `LR`, `C++`, `lr=1e-2` and `-- --flag` work (put `--` before a word that starts with a dash). A word of one or two characters must stand alone: `LR` finds "LR 0.1" and "lr=1e-2" but not "LRU". Longer words also match inside other words: `token` finds "tokenizer". Put a phrase in double quotes inside single quotes: `taskvoice findings '"small split"'`. Coding agents get the same results from the MCP `search_findings` tool. In a terminal, the matching words are bold and underlined.

| To do this | Add to the command |
| --- | --- |
| Show attached notes such as `git:`, `transcript:` and `meeting:` | `-v` |
| Keep findings with a tag (repeat to require several) | `-t paper` |
| Keep findings logged in a date range | `--since 2026-12-01`, `--until yesterday` or `--since 7d` |
| Keep findings logged on a Git branch | `--branch=NAME`, or `--branch` for the current branch |
| Show at most five results (default 25) | `-n 5` |

The branch comes from the `git:` note that taskvoice attaches inside a repository. Run `taskvoice findings --help` for every date form. In Taskwarrior, use `task +finding completed`. Substitute your tag if you changed `behavior.finding_tag`.

## Ask questions

`ask` sends a question to your language model, with selected open and completed tasks, findings and their notes. It makes no task changes. Check [what gets sent](privacy.md#what-leaves-your-machine) before using `--all` to include other projects.

```bash
taskvoice ask "What format did the editor ask for?"
```

taskvoice sends up to 16,000 characters of task data (about 4,000 tokens; change it with `ask.context_chars` in [your config](configuration.md#all-settings)): the five most urgent open tasks, then the tasks and findings that share words with the question, then the rest by urgency and date while there is room. The answer says when nothing matched among what was sent. Check important details against the original findings.

In a terminal the answer appears line by line as your model writes it, and <kbd>Esc</kbd> stops it. In a pipe, with `--plain` or with `--json`, taskvoice prints the whole answer once it is complete. If the connection breaks, the part already shown stays and the command ends with an error.

To speak your question, run `taskvoice ask` and press <kbd>Enter</kbd> when you are done. The question stays above the answer as it was understood. To use a file, pass `--file` followed by its path. If a spoken question cannot be transcribed, it waits in [the inbox](capture.md#review-captures-later-the-inbox).

### Check the sources of an answer

Every task and finding sent with the question carries a reference: `#12` for an open task, the first eight characters of its UUID (such as `1a2b3c4d`) for a finding or completed task. The model is asked to cite them in brackets, and taskvoice checks each one against what it sent:

![taskvoice ask What did the editor ask for? in the paper project. The answer says the editor needs the draft as a PDF, citing a finding by its UUID prefix, and that Send draft is due tomorrow, citing task 5. The Sources list below names the finding Editor needs a PDF and the open task Send draft with its due date.](assets/ask.png)

The picture ends at the Sources list; the line after it, how much was searched, is not shown.

- In a terminal, a **Sources** list follows the answer, one line per cited task or finding, and a last line says how many open tasks, recent completions and findings were searched in which project.
- A reference that matches nothing sent is marked `(unverified)` in the answer and named below it. Treat that part of the answer as unsupported.
- `--sources` shows each cited record in full instead, with every note, its dates and its UUID, also when the output is piped. Open one in Taskwarrior with `task UUID info`.

```bash
taskvoice ask --sources "Why did we keep the old tokenizer?"
```

### Search by meaning

Keywords miss a finding worded differently from your question: “Why did we drop the old tokenizer?” shares no word with “Kept v1 because of BPE merges”. If your language model server also runs an embedding model, name it in `llm.embedding_model` (for example `nomic-embed-text` on Ollama, or the model a llama.cpp server started with `--embeddings` serves). When not everything fits in `ask.context_chars`, taskvoice then sends the tasks and findings closest in meaning to the question after those that share its words, and the line under the sources says so.

- It is off by default. When on, it sends the text of tasks and findings in scope to the server's `/embeddings` endpoint: see [what leaves your machine](privacy.md#what-leaves-your-machine).
- The results are kept in `embeddings.bin` in the state directory, so later questions only send the question itself and new or changed tasks. With many tasks, the first few questions send them bit by bit.
- If the server fails, `ask` chooses by words alone and says why. `findings` always searches exact words.

## Status and digest

`status` counts your active, overdue, open and waiting tasks and those untouched for 14 days or more, and says when captures wait in [the inbox](capture.md#review-captures-later-the-inbox).

```bash
taskvoice status
```

For [shell prompts and directory changes](integrations.md), `--oneline` prints one line. With `--cooldown 60m` as well, it prints that line at most once an hour per project, and nothing when no task is active, overdue or open and nothing waits in the inbox. You can give seconds (`30s`), minutes (`60m`) or hours (`2h`).

`digest` reports what you completed and noted in the past seven days.

```bash
taskvoice digest
```

Use `--since 30` for the last 30 days. Add `--summarize` to have your language model write a short summary. If that fails, you still get the report, with a warning.

`digest`, `standup` and `context` are laid out for reading on a terminal. In a pipe they are plain Markdown, for example `taskvoice digest > week.md`.

### Stand-up

For a daily stand-up, `standup` prints what you completed and the findings you logged since the last working day, then today's active, overdue and due tasks, and the tasks that wait on another open task (`depends`), also one in another project.

```bash
taskvoice standup
```

On a Monday it starts on Friday. After a gap, when nothing was done on the last working day, it starts on the last day you completed something, up to 30 days back. `--since 2026-12-14`, `--since yesterday` or `--since 3d` sets the first day yourself. It asks no model. `--json` prints the same sections (`done`, `findings`, `active`, `overdue`, `due_today`, `blocked`), with `since` and why it starts there (`since_reason`).

## Pause and resume a project

Before you switch to other work, write down where you are and what comes next.

```bash
taskvoice pause "The baseline passed. Next: compare the two tokenizer outputs."
```

The note belongs to the [current project](projects.md#how-the-project-is-chosen). taskvoice also keeps which tasks were started, the branch and the commit. Back in the repository, `resume` shows the note with the task you were on, its current number, and what changed since you paused.

```bash
taskvoice resume
```

```text
Paused 3 days ago in paper · main@3f2c1ab
  The baseline passed. Next: compare the two tokenizer outputs.

You were on
  #12 Compare the tokenizer outputs · still started

Since then
  2 added: Write the related work · Rerun the baseline
  1 new finding: Batch 64 diverged on fp16
  4 commits since 3f2c1ab
```

A new `pause` replaces the project's note, and `resume --clear` deletes it after showing it. To pass the note through a pipe, omit the text. Neither command changes a task. The note stays in your [state directory](privacy.md#what-is-stored-on-your-machine), readable only by you, and nothing but `resume` reads it: not `context`, not coding agents and not your models.

## Scope and servers

- `--all` covers every project for `today`, `triage`, `findings`, `ask`, `digest`, `standup`, `context` and `done` queries. [`context` prints a brief for coding agents](coding-agents.md#agents-without-mcp).
- Outside a Git repository, or with `--no-project`, these commands show every project anyway.
- If taskvoice cannot derive a project from a Git repository name, choose one with `-p PROJECT` or set `project` in `.taskvoice.toml`. Without either, commands that look at one project stop and say so.
- You can use all the commands on this page without a model server except `ask` and `digest --summarize`.

Next: [Record and summarize meetings](meetings.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Keyboard reference](keys.md)
