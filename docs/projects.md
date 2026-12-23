# How taskvoice picks a project

Check which Taskwarrior project you’re working in and change it for one command or a whole repository.

```bash
taskvoice today --plain
```

Look for the project name in brackets. Inside a repository called `paper`, you’ll normally see `[paper]`. Outside Git, new items normally have no project and listings cover **all projects**. taskvoice ignores [Taskwarrior’s context filter](#taskwarriors-context-is-ignored).

To check a different project for this command alone, replace `paper` with its name.

```bash
taskvoice -p paper today --plain
```

[Turn off detection](#turn-it-off) · [Worktrees](#worktrees) · [Repository settings](#per-repository-settings)

## How the project is chosen

For a new capture, taskvoice picks the **default project** using the first rule that applies. Check each card in [Review](capture.md#the-review-screen). A new task or finding can name its own project, which takes precedence over the default.

1. `-p PROJECT` (or `--project PROJECT`) on the command line.
2. The Git repository that contains the current directory, while `behavior.auto_detect_repo` is on (the default). The project is `project` from the repository's `.taskvoice.toml`, or else the repository's directory name, cleaned up as described in [Name cleanup](#name-cleanup).
3. The last repository you used in these two cases.
   - `taskvoice toggle` (the [global hotkey](integrations.md#global-hotkey)) running outside any repository.
   - a coding agent's request over MCP that names neither a directory nor a project, when neither the client's project folder (`CLAUDE_PROJECT_DIR` or the client's first root) nor the server's starting directory is in a repository, and the server has no `-p` or `--lock-project` (see [how tool calls behave](coding-agents.md#how-tool-calls-behave)).

   taskvoice remembers a repository whenever a capture, `add`, `note`, `ask` or meeting runs in it. The shell hook from `taskvoice install shell` also records the repository you `cd` into. Its project is then chosen as in rule 2. The project name remembered with it counts only when Git cannot read the repository.
4. If none applies, new items have no project.

### When a project override matters

- [`done` with an ID or UUID](daily-use.md#complete-a-task-with-done) can complete a task from another project. [Undo](undo-and-retry.md#preview-and-undo) works across projects too.
- `-p` changes the default project. Inside a repository, that repository's `.taskvoice.toml` still applies its tags, vocabulary, instructions, finding tag and meetings folder. Its `sync_markdown` file is not updated when `-p` names a different project.
- If a repository's directory name has no letters or digits, taskvoice cannot make a project name from it. It warns you, and new items have no default project. Captures then send the language model none of your existing tasks, projects or tags, and the Markdown brief is not updated. To read across projects, use an explicit all-projects option or `--no-project`. Set `project` in `.taskvoice.toml` or pass `-p`.

## Turn it off

| To | Use |
| --- | --- |
| Run one command without a default project | `--no-project` (cannot be combined with `-p`) |
| Never use the repository as the project | `behavior.auto_detect_repo = false` in your config ([Configuration](configuration.md)) |
| Save one item without a project | `-` in the project field of its card in Review ([Change an item](capture.md#change-an-item)), or `--global` on `add` and `note` |
| See every project in a listing | `--all` on `today`, `triage`, `findings`, `digest`, `standup`, `context` and `meeting list` |

`--no-project` disables repository detection and clears the default project. Listings and changes to existing tasks can span **all projects**. A project named for one item still applies, also when you open a waiting capture with `taskvoice inbox --no-project`.

## Subprojects

A project includes its subprojects. Inside a repository whose project is `paper`, taskvoice shows tasks from `paper` and `paper.icml`, but not from `paper-private`. Setting `project = "paper.icml"` in `.taskvoice.toml` narrows a repository to that subproject.

## Worktrees

- All worktrees of a normal repository share one project, named after the main repository's directory.
- In a bare-repository layout (the Git data lives in a folder such as `repo.git` or `.bare`, with the worktrees beside it), each worktree is named after its own directory. Set `project` in `.taskvoice.toml` to give them one project.
- `.taskvoice.toml` is read from the root of the worktree you are in.

## Name cleanup

- Project names keep letters, digits, `.` and `_`. Runs of spaces, `-` and `/` become one `-`, and other characters are dropped. For example, `my / Paper 2026!` becomes `my-Paper-2026`.
- Tags are lowercased and lose a leading `+` or `#`. Spaces and `_` become `_`, `-` stays, and other punctuation is dropped. For example, `+gpu kernel` becomes `gpu_kernel`, and `#CUDA` becomes `cuda`.
- Taskwarrior's reserved words, such as `pending`, `due` or `today`, cannot be tags. `add` and `note` reject them. Captures drop them.
- When a project or tag given on the command line (`-p`, `--lock-project`, `-t`) is saved in another form, taskvoice says so on stderr, for example ``note: project `My Paper` is saved as `My-Paper` ``. Not with `--json` or `status --oneline`.
- Task titles and notes keep their wording, emoji and accents. Tabs and line breaks become spaces, and terminal control codes, such as colors in pasted text, are removed before anything reaches Taskwarrior.

## Taskwarrior's context is ignored

taskvoice ignores any context you set with `task context`, so that filter never hides tasks from it. Scoping comes only from the project chosen above.

## Per-repository settings

Create `.taskvoice.toml` at the root of your Git repository. Every key is optional. For a shared project name across clones you only need one line.

```toml
project = "paper"
```

> **Before saving files in your repository**, decide who should see them. `sync_markdown` can include transcript annotations. `meetings_dir` stores summaries with full transcripts. [Check which paths to ignore in Git](privacy.md#files-written-into-your-repository).

<details>
<summary>Example with tags, vocabulary and Markdown files</summary>

```toml
project = "paper.icml26"
tags = ["research"]
vocabulary = ["FlashAttention-3", "SwiGLU", "Muon"]
finding_tag = "note"
sync_markdown = ".taskvoice/TASKS.md"
meetings_dir = ".taskvoice/meetings"
instructions = "Keep task descriptions short."
```

</details>

| Key | What it does |
| --- | --- |
| `project` | Project for this repository, instead of its directory name |
| `tags` | Default tags for new tasks and findings in this repository |
| `vocabulary` | Terms added to the `vocabulary` in your own config, sent to the speech server and the language model once you [approve them](#approve-text-for-your-models) |
| `finding_tag` | Tag that marks findings here, instead of `behavior.finding_tag` |
| `sync_markdown` | A Markdown file that taskvoice keeps up to date with the project's open tasks and recent findings, like the brief `taskvoice context` prints, once you [approve it](#approve-text-for-your-models) |
| `meetings_dir` | Folder for [meeting summaries](meetings.md), instead of `meeting.dir`, once you [approve it](#approve-text-for-your-models) |
| `instructions` | Instructions for the language model in this repository, added after your own ([Custom instructions](configuration.md#custom-instructions)) once you [approve them](#approve-text-for-your-models) |
| `language` | Language for task descriptions, findings and meeting notes captured here, such as `en`, `de` or `pt-BR`, whatever language you speak or type. Without it they stay in the language of your words. Only a language code, with a script or region if you need one (`zh-Hant`, `es-419`), is accepted; anything else is ignored with a warning |

### Approve text for your models

`instructions` and `vocabulary` go into what taskvoice sends to your speech server and language model, so a repository you clone could use them to steer how your captures become tasks. taskvoice uses them only after you approve that exact text. `sync_markdown` and `meetings_dir` need the same approval, because they write your tasks, findings and meeting transcripts into the repository, where a commit can publish them: until then the brief is not written and meeting notes stay in your meeting folder.

- An interactive capture in the repository (`taskvoice`, `record`, `text`, `ask` or a new `meeting`) shows the text once and asks `[y/N]`. Yes sends it from then on. Any other answer leaves it out and is remembered, so it does not ask again. If you close the prompt without answering, this run leaves it out and the next one asks again.
- Every other run leaves the text out and says so once, naming the command that approves it. That covers `--yes`, `--json`, piped input, `inbox`, `meeting reprocess` and the hotkey (whose notice goes to its [log](troubleshooting.md#the-hotkey-does-nothing-or-its-capture-fails)). Text you declined is left out without a notice. A change with `add`, `note`, `done`, `undo`, `today` or `triage` that leaves an unapproved `sync_markdown` unwritten says so too.
- `taskvoice trust` shows this repository's text, which file `sync_markdown` would fill with the tasks of which project (its subprojects included) and which findings, and where `meetings_dir` would keep the notes of the meetings you record there, and asks. Hidden characters, which a model reads but a terminal does not show, appear as codes such as `\u{200b}`. Control characters, such as those that start a terminal sequence, are removed from the text before it is shown and before it is sent. Pass a path for another repository, `--yes` to approve without asking, `--list` to see every decision, and `--revoke` to withdraw one.
- When you change `instructions`, `vocabulary`, `sync_markdown` or `meetings_dir`, taskvoice asks again. While `sync_markdown` is set, so does a change of the file's `finding_tag` or of the project the brief is for (`project`, or the repository's name when the file names none). A change of your own `behavior.finding_tag` does not, nor does changing other keys.
- `taskvoice doctor` lists text that waits for a decision in its "Configuration" row.
- The MCP server never sends repository text to a model.

Decisions are kept in `repo_trust.json` in the [state directory](privacy.md#what-is-stored-on-your-machine), readable only by you, with the file's path and a SHA-256 digest of the text, not the text itself.

What the file can do without approval: choose the project (`project`), add tags (`tags`, `finding_tag`), and name the language of descriptions (`language`, only a code such as `de` or `pt-BR`, which leaves no room for instructions). It cannot change your servers, keys or any other setting from your config file, and even once approved it cannot write outside the repository (paths are confined as described below).

### File and path rules

- The file is read only while automatic detection is on, so not with `--no-project` or `behavior.auto_detect_repo = false`. When the hotkey falls back to the last repository, that repository's file applies.
- `sync_markdown` and `meetings_dir` must be relative paths inside the repository. Avoid absolute paths, `..`, anything inside `.git` and symbolic links. `sync_markdown` needs a `.md` or `.markdown` extension.
- `sync_markdown` updates after task changes only when the active project matches the repository’s project. A coding agent can trigger a refresh too. Undo refreshes only the current repository’s file.
- `add --global` and `note --global` skip repository tags, Git annotations and Markdown sync. Creating an item explicitly without a project over MCP also skips sync. Code references you name with `note --ref` are still saved.
- taskvoice only overwrites a Markdown brief it generated. It refuses to replace other files, including unreadable or non-UTF-8 files.
- In `meetings_dir`, taskvoice writes each new summary under a new name and only rewrites summaries it wrote.
- taskvoice warns and ignores unknown keys and rejected paths. If the TOML is invalid, it ignores the whole file. It also warns and ignores the file when `.taskvoice.toml` is a symbolic link, a pipe or a device instead of a regular file, or far larger than a settings file needs to be.
- taskvoice reports one problem at a time, so fix it and run again. `taskvoice doctor` shows it too.

Next: [Daily commands](daily-use.md) · [Hotkey, terminals and shell](integrations.md) · [Configuration](configuration.md)
