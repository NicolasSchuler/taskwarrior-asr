# How taskvoice picks a project

For anyone wondering where a task went, or setting up a repository: learn how taskvoice picks the Taskwarrior project, how to override it, and what a `.taskvoice.toml` file can set.

Run taskvoice inside a Git repository, and everything you add is filed under a Taskwarrior project named after that repository. Commands that read tasks, such as `today`, `findings` or `ask`, then show only that project. Outside any repository there is no project: new tasks are global, and those commands show every project.

## How the project is chosen

The first rule that applies wins:

1. `-p PROJECT` (or `--project PROJECT`) on the command line.
2. The Git repository that contains the current directory, while `behavior.auto_detect_repo` is on (the default). The project is `project` from the repository's `.taskvoice.toml`, or else the repository's directory name, cleaned up as described in [Name cleanup](#name-cleanup).
3. The last repository you used, but only in two cases:
   - `taskvoice toggle` (the [global hotkey](integrations.md#global-hotkey)) running outside any repository;
   - a coding agent's request over MCP that names neither a directory nor a project, when the server was started outside any repository and without `-p` (see [Share tasks with your coding agent](coding-agents.md)).

   taskvoice remembers a repository whenever a capture, `add`, `note`, `ask` or meeting runs in it. The shell hook from `taskvoice install shell` also records the repository you `cd` into.
4. No project: the task is global.

Good to know:

- `-p` changes only the project. Inside a repository, that repository's `.taskvoice.toml` still applies its tags, vocabulary, instructions, finding tag and meetings folder. Its `sync_markdown` file is not updated when `-p` names a different project.
- If a repository's directory name has no letters or digits, taskvoice cannot make a project name from it. It warns you, and new items get no project. Captures omit existing tasks, projects, and tags from the model request. Automatic Markdown sync is skipped. To read across projects, use an explicit all-projects option or `--no-project`. Set `project` in `.taskvoice.toml` or pass `-p`.

## Turn it off

| To | Use |
| --- | --- |
| Run one command with no project at all | `--no-project` (cannot be combined with `-p`) |
| Never use the repository as the project | `behavior.auto_detect_repo = false` in your config ([Configuration](configuration.md)) |
| Make one item global | <kbd>g</kbd> on a task or finding in Review ([Keyboard reference](keys.md)), or `--global` on `add` and `note` |
| See every project in a listing | `--all` on `today`, `triage`, `findings`, `digest`, `context` and `meeting list` |

With `--no-project`, nothing is read from Git, `.taskvoice.toml` or the last repository: new items (and `taskvoice retry --no-project`) are global, and listings show every project.

## Subprojects

A project includes its subprojects. Inside a repository whose project is `paper`, taskvoice shows tasks from `paper` and `paper.icml`, but not from `paper-private`. Setting `project = "paper.icml"` in `.taskvoice.toml` narrows a repository to that subproject.

## Worktrees

- All worktrees of a normal repository share one project, named after the main repository's directory.
- In a bare-repository layout (the Git data lives in a folder such as `repo.git` or `.bare`, with the worktrees beside it), each worktree is named after its own directory. Set `project` in `.taskvoice.toml` to give them one project.
- `.taskvoice.toml` is read from the root of the worktree you are in.

## Name cleanup

- Project names keep letters, digits, `.` and `_`. Runs of spaces, `-` and `/` become one `-`, and other characters are dropped. For example, `my / Paper 2026!` becomes `my-Paper-2026`.
- Tags are lowercased and lose a leading `+` or `#`. Spaces and `_` become `_`, `-` stays, and other punctuation is dropped. For example, `+gpu kernel` becomes `gpu_kernel`, and `#CUDA` becomes `cuda`.
- Taskwarrior's reserved words, such as `pending`, `due` or `today`, cannot be tags. `add` and `note` reject them; captures drop them.

## Taskwarrior's context is ignored

taskvoice ignores any context you set with `task context`, so that filter never hides tasks from it. Scoping comes only from the project chosen above.

## Per-repository settings

Put a `.taskvoice.toml` file at the root of a Git repository to change how taskvoice treats it. Every key is optional:

```toml
project = "paper.icml26"
tags = ["research"]
vocabulary = ["FlashAttention-3", "SwiGLU", "Muon"]
finding_tag = "note"
sync_markdown = ".taskvoice/TASKS.md"
meetings_dir = ".taskvoice/meetings"
instructions = "Focus on benchmark numbers, regressions, and ablation action items"
```

| Key | What it does |
| --- | --- |
| `project` | Project for this repository, instead of its directory name |
| `tags` | Tags added to every new task and finding from this repository |
| `vocabulary` | Terms added to your global `vocabulary`, sent to speech-to-text and the LLM |
| `finding_tag` | Tag that marks findings here, instead of `behavior.finding_tag` |
| `sync_markdown` | A Markdown file that taskvoice keeps up to date with the project's open tasks and recent findings, like the brief `taskvoice context` prints |
| `meetings_dir` | Folder for [meeting summaries](meetings.md), instead of `meeting.dir` |
| `instructions` | LLM instructions for this repository, added after your global ones ([Custom instructions](configuration.md#custom-instructions)) |

Rules:

- The file is read only while automatic detection is on, so not with `--no-project` or `behavior.auto_detect_repo = false`. When the hotkey falls back to the last repository, that repository's file applies.
- `sync_markdown` and `meetings_dir` must be relative paths inside the repository: no absolute paths, no `..`, nothing inside `.git`, and no symbolic links. `sync_markdown` needs a `.md` or `.markdown` extension.
- `sync_markdown` is rewritten after each command that changes tasks while you work in this repository, including `undo` (which refreshes only the current directory's `sync_markdown`) and changes made by coding agents. taskvoice only overwrites a file it generated itself; it refuses to replace any other file (including unreadable or non-UTF-8 files) at that path.
- In `meetings_dir`, taskvoice writes each new summary under a new name and only rewrites summaries it wrote.
- Problems are reported as warnings, and taskvoice carries on:
  - Unknown keys are named and ignored.
  - A file that is not valid TOML is ignored completely.
  - A rejected path is ignored.
- taskvoice reports one problem at a time, so fix it and run again. `taskvoice doctor` shows it too.

Both `sync_markdown` and `meetings_dir` write task text, raw transcripts and meeting transcripts into your working tree, and Git commits them like any other file unless you list them in `.gitignore`. [Privacy and your data](privacy.md) shows how, and lists everything taskvoice stores.

Next: [Daily commands](daily-use.md) · [Hotkey, Kitty and shell](integrations.md) · [Configuration](configuration.md)
