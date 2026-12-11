# taskvoice documentation

For everyone using taskvoice: find the page for what you want to do, or look up a term in the glossary.

## Start here

- [Getting started](getting-started.md): install taskvoice, connect your servers and make your first capture. Go here first.
- [Connect your servers](connect-servers.md): choose and set up the speech-to-text and LLM servers, or switch to other ones.

## Everyday use

- [Capture and review](capture.md): speak, type or pipe a capture, and approve what it proposes on the Review screen.
- [Daily commands](daily-use.md): add tasks and findings without AI, plan your day, search findings, ask questions, and see your status and a digest of recent work.
- [Record and summarize meetings](meetings.md): record a meeting or summarize a recording or transcript, and turn it into tasks.
- [Undo changes and recover failed captures](undo-and-retry.md): take back a change, or retry a capture that failed.
- [Hotkey, Kitty and shell](integrations.md): capture from a global hotkey, a Kitty overlay or shell aliases.
- [Share tasks with your coding agent](coding-agents.md): let Claude Code or another MCP client read and update your tasks.

## Look it up

- [Configuration](configuration.md): the config file, API keys, custom instructions and environment variables.
- [Keyboard reference](keys.md): the keys on each screen.
- [Scripting, JSON output and exit codes](scripting.md): plain output, JSON and exit codes for scripts.
- [Troubleshooting](troubleshooting.md): fixes by symptom, and the known limitations.
- `taskvoice COMMAND --help`: every option of a command. The main capture commands also show examples. Global options, such as `--plain`, `--json`, `--yes` or `-p`, go before or after the command name.

## Understand

- [How taskvoice picks a project](projects.md): where your tasks go, and the settings a repository can add.
- [Privacy and your data](privacy.md): what leaves your machine, what is stored, and how to delete it.

## Proposed features

- [Proposed improvements to taskvoice](feature-proposals.md) ranks ideas for future work and shows how each would fit into everyday use.

## Glossary

- **Capture:** one voice or text input. taskvoice transcribes it if needed and proposes items from it.
- **Task:** a Taskwarrior task. The Review screen labels a proposed new task "todo".
- **Finding:** a note worth keeping. It is stored as a completed Taskwarrior task tagged `+finding` (change the tag with `behavior.finding_tag`), so it never shows up among your open tasks. `taskvoice note` adds one, and `taskvoice findings` lists them.
- **Project:** the Taskwarrior project a task is filed under. By default it is named after the Git repository you are in.
- **Review:** the screen where you approve, change or discard proposed items before they are saved.

Back to the [taskvoice README](../README.md).

Next: [Getting started](getting-started.md)
