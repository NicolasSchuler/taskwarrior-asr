<h1 align="center">taskvoice</h1>

<p align="center">
  <strong>Talk to Taskwarrior.</strong><br>
  Turn speech or typed text into Taskwarrior tasks and findings, filed under the Git repo you're in.
</p>

<p align="center">
  <a href="docs/getting-started.md">Getting started</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/troubleshooting.md">Troubleshooting</a>
</p>

<p align="center">
  <img src="docs/assets/demo.gif" width="800" alt="Terminal recording: in a Git repository named paper, the user runs taskvoice and speaks while a live waveform moves. The Review screen proposes a task due tomorrow, a finding, and marking an existing task done. One key press raises the task's priority, and Enter saves all three and prints a receipt.">
</p>

You're deep in something and three thoughts arrive at once. Run `taskvoice`, say them, and press <kbd>Enter</kbd>. taskvoice writes down what you said, sorts it into new tasks, findings and updates to tasks you already have, and files everything under the project you're working in. You check it all before anything lands in Taskwarrior.

## What you say, what you get

> "Tomorrow I need to rerun the ablation with the lower learning rate. The higher learning rate diverged in half precision. Oh, and the tokenizer test is fixed."

```text
✓ #5  Rerun the ablation with the lower learning rate  proj:paper · due:Tomorrow · P:H
◆ logged (+finding)  Higher learning rate diverged in half precision  proj:paper
✓ done #1  Fix the tokenizer test
  undo: taskvoice undo · 4.1s
```

That's one new task with a due date, one *finding*, and one existing task marked done. The high priority came from a single key press on the Review screen. A finding is a note worth keeping: it stays out of your task list but turns up in `taskvoice findings` and `taskvoice ask`.

<sub>Real output from the recording above, made with a small 3B model. Your LLM chooses the exact wording.</sub>

## Why you'll like it

- **It knows where you are.** Inside a Git repo, tasks go to that repo's Taskwarrior project. No flags, no project names to type. → [How projects are chosen](docs/projects.md)
- **You stay in charge.** Proposals wait on a Review screen, where single keys turn a task into a finding, make it global or set its priority, and <kbd>e</kbd> opens everything in your editor. Only the global hotkey and `--yes` skip Review, on purpose. → [Capture and review](docs/capture.md)
- **Your models, your machine.** Use any OpenAI-compatible speech-to-text and LLM server, local or in the cloud. taskvoice talks only to the two you configure (blocking cross-host redirects), so with local servers nothing leaves your computer. → [Privacy](docs/privacy.md)
- **Nothing gets lost.** Voice captures are saved before they're sent. If transcription fails, `taskvoice retry` picks the capture up later; if the LLM fails, your words still arrive as one task. And `taskvoice undo` takes back the latest change to your tasks. → [Undo and retry](docs/undo-and-retry.md)

## More than quick capture

```bash
taskvoice text "email the reviewers by Friday"   # type instead of talk
taskvoice add "Review PR 214" --due tomorrow     # instant, no AI involved
taskvoice done flaky test                        # finish a task by naming it
taskvoice today                                  # what to work on now, one key per action
taskvoice ask "what did I decide about the tokenizer?"
taskvoice meeting --title "Weekly sync"          # record, then get a summary, decisions and tasks
taskvoice install hotkey                         # print a global-hotkey binding for your desktop
```

→ [Daily commands](docs/daily-use.md) · [Meetings](docs/meetings.md) · [Hotkey, Kitty and shell](docs/integrations.md)

## What you need

- macOS or Linux, with [Taskwarrior](https://taskwarrior.org/) 2.x or 3.x
- A speech-to-text server and an LLM server with OpenAI-compatible APIs, local or in the cloud. The LLM must be able to reply in JSON. Not sure what to use? See [Connect your servers](docs/connect-servers.md).
- A microphone, if you want to talk (`taskvoice text` works without one)
- Rust 1.89 or newer, to build it

`add`, `note`, `done`, `today` and the MCP server need only Taskwarrior.

## Install

taskvoice is built from source for now:

```bash
git clone https://github.com/NicolasSchuler/taskwarrior-asr.git
cd taskwarrior-asr
cargo install --locked --path .
```

<details>
<summary>New to Taskwarrior, or building on Linux?</summary>

Install Taskwarrior and run it once so it creates `~/.taskrc`:

```bash
brew install task              # macOS
sudo apt install taskwarrior   # Debian and Ubuntu
task                           # answer yes to create ~/.taskrc
```

On Linux, the build also needs a C compiler, pkg-config and the ALSA headers:

```bash
sudo apt install build-essential pkg-config libasound2-dev
```

</details>

## Quick start

```bash
taskvoice init      # connect your speech-to-text and LLM servers
taskvoice doctor    # check that everything answers
cd your-project     # any Git repository
taskvoice           # speak, press Enter, review, press Enter to save
```

When switching servers with `taskvoice init`, enter the key again for the new server. [API key settings](docs/configuration.md#api-keys) explain how environment overrides work.

Changed your mind? Run `taskvoice undo`. The [getting started guide](docs/getting-started.md) walks through each step and shows what you'll see.

## Use it from your coding agent

The built-in MCP server needs only Taskwarrior, no speech or LLM server. With Claude Code:

```bash
claude mcp add --scope user taskvoice -- taskvoice mcp
```

Your agent can now list a repo's open tasks and findings, add tasks, log findings and mark tasks done, and `taskvoice undo` steps back through its changes like any other. → [Coding agents](docs/coding-agents.md)

## Documentation

Capture and review, meetings, keys, configuration, privacy and troubleshooting are covered in the [documentation](docs/README.md). Every command also explains itself with `taskvoice COMMAND --help`.

## Project status

taskvoice is young (version 0.1.0) and tested on macOS and Ubuntu. Commands and settings may still change before 1.0. Skim the [known limitations](docs/troubleshooting.md#known-limitations) before you rely on it.

## Contributing and license

Build, test and docs conventions are in [CONTRIBUTING.md](CONTRIBUTING.md). taskvoice is released under the [MIT License](LICENSE).
