# Daily commands

Use these commands to plan your day, finish work and look up what you learned along the way.

[Add a task or note](#quick-commands-no-ai-needed) · [Finish a task](#complete-a-task-with-done) · [Plan](#plan-your-day) · [Search](#search-findings) · [Ask](#ask-questions) · [Digest](#status-and-digest) · [Stand-up](#stand-up) · [Pause](#pause-and-resume-a-project)

## Quick commands, no AI needed

`add`, `note` and `done` **write immediately**. Check your [project](projects.md#how-the-project-is-chosen) with `taskvoice today --plain` first. For a chance to edit proposals before saving, try [typed capture](capture.md#capture-typed-or-piped-text).

### Add a task

```bash
taskvoice add "Send draft" --due tomorrow --priority H
```

The receipt shows the task ID, project, date and priority. The task appears in [Today](#plan-your-day).

| To do this | Add to the command |
| --- | --- |
| Hide it until next week | `--wait +1w` |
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

Inside a repository, `note` adds a `git: BRANCH@COMMIT` annotation by default. A [global note](projects.md#turn-it-off) skips this annotation. To change the tag or switch off the Git annotation, see `behavior.finding_tag` and `behavior.attach_git_context` in [the settings reference](configuration.md#all-settings).

To point a finding to the code it is about, add `--ref` with a file or folder in the repository, optionally with a line or range. Paths are looked up from the current folder, then from the repository root. Repeat `--ref` for up to 10 references.

```bash
taskvoice note "Retries hide the rate limit" --ref src/llm/client.rs:40-52
```

Each reference becomes an annotation such as `ref: src/llm/client.rs:40-52@3f2c1ab`, which `task information` shows as it is. The commit is left out when `behavior.attach_git_context` is off. A path outside the repository (also through a symbolic link), a path that does not exist, and a path with control or invisible characters (also behind a link) are refused, and nothing is saved. A path outside gets the same answer whether or not it names something there, and taskvoice decides it from the name where it can, without looking; an absolute path must start with the repository's folder as Git names it.

Both `note` and `add` accept `-t` and `--global`. To pass text through a pipe, omit the text argument.

### Complete a task with `done`

> **Check the target.** A numeric ID or UUID selects a task even if it belongs to another project. Taskwarrior can reassign numbers. Use a UUID for a stored reference.

1. Find the task in `taskvoice today --plain` or in Taskwarrior.
2. Replace `TASK_ID` with its current positive number or UUID.

   ```bash
   taskvoice done TASK_ID
   ```

You can also use words, such as `taskvoice done send draft`. A task whose description or tags contain every word, or the whole phrase, is a match; if it is the only one, it is completed immediately. Words such as "the" or "to" do not count. The search covers open tasks in the current project, or every project with `--all` or outside Git.

If no task contains every word, `done` never guesses. Suppose you type `taskvoice done send invoice` and the closest task is "Send manuscript". In a terminal, `done` shows that task with its project and due date, names the words it found (`send`) and the ones missing (`invoice`), and asks `Complete it? [y/N]`. Press <kbd>Enter</kbd> to cancel. With `--yes`, `--first`, `--json` or without a terminal, it completes nothing, lists the closest tasks and exits with code 1; `--json` prints them with `"reason": "weak_match"`. Pass the task ID to complete it.

<details>
<summary>What happens if several tasks match?</summary>

In a terminal, type the number of the task you mean, such as `#5` or `5`, or press <kbd>Enter</kbd> on its own to cancel. When there are more matches than the list shows, the number of any of them works. Without a terminal, or with `--json` or `--yes`, the command lists the matches with their project and due date and exits with code 1. Adding `--first` completes the highest-ranked match without asking; it never picks a task that is missing some of the words. A number on its own must still be a valid ID.

Example output from a script running `taskvoice done test` in a test repository follows.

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

![Today in the paper project lists six ready tasks, one of them active: the active Write the related-work section first, then an overdue task, then Send draft, due tomorrow with high priority. Enter on Fix the tokenizer test shows its note, The failing case is the empty string. s starts Send draft, which moves to the top. d completes Write the related-work section, and the status line says completed, u undo. u brings it back and the status line says undone.](assets/today.gif)

In this recording, <kbd>Enter</kbd> shows a task's note, <kbd>s</kbd> starts a task, <kbd>d</kbd> completes another and <kbd>u</kbd> takes that back.

Today (alias `focus`) shows active tasks first, then overdue tasks, then the rest by urgency. Waiting tasks count toward the total waiting, but stay out of the list.

1. Select a task with <kbd>↑</kbd> or <kbd>↓</kbd>. <kbd>Enter</kbd> shows its notes, tags and dates.
2. Press <kbd>s</kbd> to start or stop it, <kbd>a</kbd> to add a note, <kbd>w</kbd> to wait a week or <kbd>d</kbd> to finish. The selection follows a task if it moves.
3. The status line says what happened, such as `✓ completed Send draft · u undo`. Press <kbd>u</kbd> to take it back.
4. Press <kbd>q</kbd> to leave. Changes take effect as you make them, and a summary of them stays in the terminal.

### Revisit neglected tasks

```bash
taskvoice triage
```

Triage shows one stale task at a time. By default these are open tasks that haven’t changed for 14 days and are neither started nor waiting.

![Triage in the paper project on the second of three stale tasks, Ask the venue about supplementary video, untouched for 31 days and due in 5 days. The status line above it says the previous task was raised to priority H, with u to undo. The keys below are d done, n keep, w +7d, p prio, x del, ? help and q quit.](assets/triage.png)

Press <kbd>n</kbd> or <kbd>Enter</kbd> to keep the task unchanged, <kbd>p</kbd> to change its priority, <kbd>w</kbd> or <kbd>W</kbd> to defer it, or <kbd>d</kbd> to complete it. <kbd>k</kbd> goes back a card. After the last card, press <kbd>Enter</kbd> or <kbd>q</kbd> to leave.

Both screens take the same keys, and <kbd>?</kbd> lists them. <kbd>x</kbd> asks to delete and only <kbd>y</kbd> confirms. <kbd>u</kbd> undoes the screen's own last change, never one made elsewhere in the meantime, and each recorded change is also a step for `taskvoice undo`. If the selection doesn’t fit, enlarge the terminal to enable task actions. Use `--plain` or redirect output for a noninteractive list. See [all keys](keys.md#today).

### Issues from GitHub, GitLab, Jira or Linear

If [bugwarrior](https://github.com/GothenburgBitFactory/bugwarrior) turns your issues into Taskwarrior tasks, taskvoice shows the issue each task came from.

1. Let bugwarrior give the issues the project of your repository (its `project_template` option), and run `bugwarrior pull`, by hand or on a schedule.
2. In `taskvoice today` a linked task shows `↗ acme/repo#12` on its row. <kbd>Enter</kbd> shows the issue's address, which most terminals open with a click. Triage shows it on the card.
3. `taskvoice context` lists the links under each task, and so do the MCP tools for [coding agents](coding-agents.md#read-project-data).

taskvoice only reads the links bugwarrior stores (`githuburl`, `gitlaburl`, `bitbucketurl`, `jiraid` and `jiraurl`, `linearidentifier` and `linearurl`) and never changes them. An address that is not a plain `http://` or `https://` one is never shown.

## Search findings

```bash
taskvoice findings editor
```

In the `paper` example the result includes the note you saved.

```text
◆ Findings (+finding) [paper] · 1 entry

  2026-12-13  Editor needs a PDF
```

`findings` (alias `notes`) lists the newest entries first. Omit the query to browse. Every search word must appear in the description, project, a tag or an annotation; letter case is ignored. Words are searched exactly as typed, so `LR`, `C++`, `lr=1e-2` and `-- --flag` work (put `--` before a word that starts with a dash). A word of one or two characters must stand alone: `LR` finds "LR 0.1" and "lr=1e-2" but not "LRU". Longer words also match inside other words: `token` finds "tokenizer". Put a phrase in double quotes inside single quotes: `taskvoice findings '"small split"'`. Coding agents get the same results from the MCP `search_findings` tool. In a terminal, the matching words are bold and underlined.

| To do this | Add to the command |
| --- | --- |
| Show annotations such as `git:`, `transcript:` and `meeting:` | `-v` |
| Keep findings with a tag (repeat to require several) | `-t paper` |
| Keep findings logged in a date range | `--since 2026-12-01`, `--until yesterday` or `--since 7d` |
| Keep findings logged on a Git branch | `--branch=NAME`, or `--branch` for the current branch |
| Show at most five results (default 25) | `-n 5` |

The branch comes from the `git:` annotation that `note` adds inside a repository. Run `taskvoice findings --help` for every date form. In Taskwarrior, use `task +finding completed`. Substitute your tag if you changed `behavior.finding_tag`.

## Ask questions

`ask` sends a question and selected tasks, recent completions, findings and annotations to your language model. It makes no task changes. Check [what gets sent](privacy.md#what-leaves-your-machine) before using `--all` to include other projects.

```bash
taskvoice ask "What format did the editor ask for?"
```

taskvoice sends up to 16,000 characters of task data (about 4,000 tokens; change it with `ask.context_chars` in [your config](configuration.md#all-settings)): the five most urgent open tasks, then the tasks and findings that share words with the question, then the rest by urgency and date while there is room. The answer says when nothing matched among what was sent. Check important details against the original findings.

In a terminal the answer appears line by line as your model writes it, and <kbd>Esc</kbd> or <kbd>Ctrl</kbd>+<kbd>C</kbd> stops it. A server that does not stream shows it all at once. Reasoning a model writes inside `<think>` tags is never shown. Piped, with `--plain` or with `--json`, taskvoice prints the whole answer once it is complete: Markdown, plain text or JSON. If the connection breaks while the answer arrives, the part already shown stays and the command ends with an error.

To speak your question, run `taskvoice ask` and press <kbd>Enter</kbd> to stop recording. In a terminal, the question stays above the answer as it was understood. To use a file, pass `--file` followed by its path. If microphone transcription fails, [check for a saved question](undo-and-retry.md#retry-a-saved-capture).

### Check the sources of an answer

Every task and finding sent with the question carries a reference: `#12` for an open task, the first eight characters of its UUID (such as `1a2b3c4d`) for a finding or completed task. The model is asked to cite them in brackets, and taskvoice checks each one against what it sent:

![taskvoice ask What did the editor ask for? in the paper project. The answer says the editor needs the draft as a PDF, citing a finding by its UUID prefix, and that Send draft is due tomorrow, citing task 5. The Sources list below names the finding Editor needs a PDF and the open task Send draft with its due date.](assets/ask.png)

The picture ends at the Sources list; the line after it, how much was searched, is not shown.

- In a terminal, a **Sources** list follows the answer, one line per cited task or finding, and a last line says how many open tasks, recent completions and findings were searched in which project.
- A reference that matches nothing sent is marked `(unverified)` in the answer and named below it. Treat that part of the answer as unsupported.
- `--sources` shows each cited record in full instead, with every annotation, its dates and its UUID, also when the output is piped. Open one in Taskwarrior with `task UUID info`.

```bash
taskvoice ask --sources "Why did we keep the old tokenizer?"
```

### Search by meaning

Keywords miss a finding worded differently from your question: “Why did we drop the old tokenizer?” shares no word with “Kept v1 because of BPE merges”. If your LLM server also runs an embedding model, name it in `llm.embedding_model` (for example `nomic-embed-text` on Ollama, or the model a llama.cpp server started with `--embeddings` serves). When not everything fits in `ask.context_chars`, taskvoice then sends the tasks and findings closest in meaning to the question after those that share its words, and the line under the sources says so.

- It is off by default. When on, it sends the text of tasks and findings in scope to the server's `/embeddings` endpoint: see [what leaves your machine](privacy.md#what-leaves-your-machine).
- Their vectors are kept in `embeddings.bin` in the state directory, so later questions only send the question itself and new or changed tasks. At most 256 texts are embedded per question, and no new request starts after 15 seconds; the rest follow with later questions.
- If the embedding request fails, `ask` chooses by keywords as before and says why on stderr (`retrieval_note` with `--json`). `findings` always searches exact words.

## Status and digest

Use `status` to count active, overdue, ready, stale and waiting tasks and check for captures awaiting retry.

```bash
taskvoice status
```

For [shell prompts and directory changes](integrations.md), `--oneline` keeps it short. Adding `--cooldown 60m` suppresses repeats for that project for an hour; a repeat in the same folder returns without running `git` or `task` at all. Together these options also suppress output when nothing is active, overdue, ready or awaiting retry. Cooldowns accept seconds (`30s`), minutes (`60m` or `60`) or hours (`2h`).

To get a Markdown report of completed tasks, findings and counts for the past week, use the default lookback of seven days.

```bash
taskvoice digest
```

Use `--since 30` for the last 30 days. Add `--summarize` to send data to the LLM for a short summary. If that request fails, you still get the report with a warning. Both `status` and `digest` use 14 days for stale tasks regardless of `triage --stale-days`.

### Stand-up

For a daily stand-up, `standup` prints what you completed and the findings you logged since the last working day, then today's active, overdue and due tasks, and the tasks that wait on another open task (`depends`), also one in another project.

```bash
taskvoice standup
```

On a Monday it starts on Friday. After a gap, when nothing was done on the last working day, it starts on the last day you completed something, up to 30 days back. `--since 2026-12-14`, `--since yesterday` or `--since 3d` sets the first day yourself. `--json` prints the same sections (`done`, `findings`, `active`, `overdue`, `due_today`, `blocked`), with `since` and why it starts there (`since_reason`). It asks no model.

## Pause and resume a project

Before you switch to other work, write down where you are and what comes next.

```bash
taskvoice pause "The baseline passed. Next: compare the two tokenizer outputs."
```

The note belongs to the [current project](projects.md#how-the-project-is-chosen). taskvoice also keeps which tasks were started and the branch and commit. Back in the repository, `resume` shows the note with the task you were on, its current number, and what changed since you paused.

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

A new `pause` replaces the project's note, and `resume --clear` deletes it after showing it. To pass the note through a pipe, omit the text. Neither command changes a task. The note stays in your [state directory](privacy.md#what-is-stored-on-your-machine), readable only by you, and nothing but `resume` reads it: not `context`, not coding agents and not your models. With `--json`, both commands print what they show as JSON.

## Scope and servers

- `--all` covers every project for `today`, `triage`, `findings`, `ask`, `digest`, `standup`, `context` and `done` queries. [`context` prints a brief for coding agents](coding-agents.md#agents-without-mcp).
- Outside a Git repository, or with `--no-project`, these commands show every project anyway.
- If taskvoice cannot derive a project from a Git repository name, choose one with `-p PROJECT` or set `project` in `.taskvoice.toml`. Scoped reads and changes to existing tasks require a resolved project or an explicit choice to work across projects.
- You can use all the commands on this page without a model server except `ask` and `digest --summarize`.

Next: [Record and summarize meetings](meetings.md) · [Undo changes and recover failed captures](undo-and-retry.md) · [Keyboard reference](keys.md)
