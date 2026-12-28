[![The taskvoice magpie carrying a golden diamond with a checkmark](assets/taskvoice.svg)](assets/taskvoice.png)

# taskvoice documentation

[Install taskvoice and check your project](getting-started.md), then choose how to work. You can start without any server.

## Start here

| I want to… | What I need |
| --- | --- |
| [Add a task or save a note](daily-use.md#quick-commands-no-ai-needed) | Taskwarrior alone |
| [Turn a sentence into tasks](getting-started.md#no-microphone) | A language model |
| [Speak and review a capture](getting-started.md#run-the-setup-wizard) | A microphone, a speech server and a language model |
| [Connect a coding agent](coding-agents.md#connect-your-agent) | An MCP client with stdio support |

[Choose your servers](connect-servers.md) · [Check what gets sent](privacy.md#what-leaves-your-machine)

## Everyday use

- [Review a capture](capture.md#the-review-screen) or [use an audio file](capture.md#capture-from-an-audio-file).
- [Plan your day](daily-use.md#plan-your-day), [find a saved note](daily-use.md#search-findings) or [ask about past work](daily-use.md#ask-questions).
- [Record a meeting](meetings.md) or [summarize existing notes](meetings.md#summarize-a-recording-or-a-transcript).
- [Set up a hotkey or shell shortcut](integrations.md) or [give an agent a project brief](coding-agents.md#agents-without-mcp).

## Get help

- [Where did my task go?](projects.md#how-the-project-is-chosen)
- [How do I undo a change?](undo-and-retry.md#preview-and-undo)
- [Where are the words of a capture that failed?](undo-and-retry.md#retry-a-saved-capture)
- [Did a write succeed before the command stopped?](undo-and-retry.md#if-a-write-might-have-succeeded)
- [Fix setup and capture errors](troubleshooting.md) or check the [known limitations](troubleshooting.md#known-limitations).

## Look it up

- [Keyboard shortcuts](keys.md) · [Settings and API keys](configuration.md) · [Configuration example](../config.example.toml) (`taskvoice config example`)
- [JSON and exit codes](scripting.md) · [MCP tools](coding-agents.md#tools) · [Guide for language models](../llms.txt)

For the options of a specific command, replace `COMMAND` in `taskvoice COMMAND --help` with its name. For example, `taskvoice add --help` shows the date formats you can use. `-h` gives a short summary. `--help` also lists the global options that command uses, such as `--plain`, `--json` and `-p`; they can go before or after the command name.

## Understand

[How projects are chosen](projects.md) · [Privacy and stored data](privacy.md) · [Undo and recovery](undo-and-retry.md)

## Glossary

| Term | Meaning |
| --- | --- |
| **Capture** | One voice or text input. taskvoice transcribes audio and proposes changes for you to review. |
| **Task** | Something to do in Taskwarrior. Review labels a proposed new task `+ TASK`. |
| **Finding** | A searchable note stored as a completed Taskwarrior task. Its tag defaults to `+finding`. Add one with `taskvoice note` and look it up with `taskvoice findings`. |
| **Project** | The Taskwarrior project a task belongs to. By default it takes its name from the current Git repository. |
| **Review** | The screen where you check, change or skip what taskvoice proposes before you save it. |
| **Proposal** | A single task, finding or change the language model suggests from a capture or meeting, shown as one card in Review. |
| **Receipt** | The summary taskvoice prints after saving or undoing changes, listing each item’s task number, project, warnings and whether undo is available. |
| **Dry-run** | A preview (`--dry-run`) that checks and prints what a capture or undo would do without changing Taskwarrior or writing files. |
| **Key bar** | The line of shortcuts at the bottom of an interactive screen, such as `[Enter] save · [Space] skip · [?] keys`. |
| **Inbox** | The captures that wait for you: those that failed, and those kept for a later Review. `taskvoice inbox` opens them. |
| **Speech server** | The program or service that turns a recording into words. |
| **Language model** | The model that sorts your words into tasks and findings. |

## For contributors

[Contributing](../CONTRIBUTING.md) · [Architecture](architecture.md) · [Roadmap: ideas not built yet](roadmap.md)

Download the taskvoice magpie as an [SVG](assets/taskvoice.svg), a [transparent PNG](assets/taskvoice-transparent.png) or a [PNG on navy](assets/taskvoice.png).

Next: [Getting started](getting-started.md) · [Back to the README](../README.md)
