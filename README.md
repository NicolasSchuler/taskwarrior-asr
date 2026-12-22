<h1 align="center">
  <img src="docs/assets/taskvoice.svg" width="128" height="128" alt=""><br>
  taskvoice
</h1>

<p align="center">
  <strong>Talk to Taskwarrior.</strong><br>
  Capture tasks and searchable notes by voice or text, right from your terminal.
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="docs/getting-started.md#run-the-setup-wizard">Voice setup</a> ·
  <a href="https://nicolasschuler.github.io/taskwarrior-asr/">Guides</a> ·
  <a href="docs/privacy.md">Privacy</a>
</p>

<a name="what-you-say-what-you-get"></a>
<a name="why-youll-like-it"></a>

> “Send the draft tomorrow. The editor needs a PDF. I finished the figures.”

By default, taskvoice uses your [Git repository’s name](docs/projects.md) as the project. In `paper`, with “Prepare figures” on your list, Review might suggest these changes.

```text
+ TODO    Send draft · tomorrow
◆ FINDING Editor needs a PDF
✓ DONE    #5 Prepare figures
```

[Edit or skip suggestions](docs/capture.md#the-review-screen), then press <kbd>Enter</kbd> to save. A **finding** is a searchable note that stays out of your open tasks. Later, `taskvoice findings editor` brings back the editor’s request.

<details>
<summary>Watch this example in the terminal</summary>

<p align="center">
  <img src="docs/assets/demo.gif" width="760" alt="Review in the paper repository. The draft gets high priority, the editor’s request becomes a finding and Prepare figures is marked done. The receipt confirms all three changes.">
</p>

This demo runs taskvoice against a temporary Taskwarrior database with simulated speech and language model responses. Pressing <kbd>p</kbd> raises the first task’s priority. The receipt shows what changed.

</details>

<a name="what-you-need"></a>
<a name="install"></a>
<a name="quick-start"></a>

## Quick start

On macOS or Linux with [Homebrew](https://brew.sh/), this adds your first task. It needs no microphone and no model server.

```bash
brew install NicolasSchuler/tap/taskvoice   # installs Taskwarrior too
task                                        # once: answer yes to create ~/.taskrc
cd REPOSITORY                               # a Git repository you work on
taskvoice add "Send the draft" --due tomorrow
taskvoice today --plain                     # the project's open tasks
```

Replace `REPOSITORY` with the folder of one of your repositories: its name becomes the Taskwarrior project. `taskvoice undo` takes the task back. [Getting started](docs/getting-started.md) explains each step and the other ways to install: `.deb` and `.rpm` packages, archives from [GitHub Releases](https://github.com/NicolasSchuler/taskwarrior-asr/releases), Cargo (`cargo install --locked taskvoice`), Nix, or a build from source.

<a name="more-than-quick-capture"></a>
<a name="use-it-from-your-coding-agent"></a>

## Choose how to start

- [Manage tasks directly](docs/daily-use.md#quick-commands-no-ai-needed) with `taskvoice add`, `note`, `done` and `today`. They need no model.
- [Type a capture](docs/getting-started.md#no-microphone) with `taskvoice text`. A language model proposes changes for Review.
- [Speak a capture](docs/getting-started.md#run-the-setup-wizard) with `taskvoice`. `taskvoice init` finds speech-to-text and language model servers on this computer or sets up a provider, and tests the connection. You can also [summarize meetings](docs/meetings.md).
- [Connect a coding agent](docs/coding-agents.md) over MCP with `taskvoice install claude` (or `codex`, `gemini`, `cursor`, `vscode`, `zed`, …), or print a project brief with `taskvoice context`. Neither needs a model server in taskvoice.

Before typing or speaking captures, [choose local or cloud servers](docs/connect-servers.md) and [check what they receive](docs/privacy.md#what-leaves-your-machine). The [global hotkey](docs/integrations.md#global-hotkey) and `--yes` save without Review.

---

<a name="documentation"></a>
<a name="contributing-and-license"></a>

[Guides on the web](https://nicolasschuler.github.io/taskwarrior-asr/) (searchable) · [Guides in this repository](docs/README.md) · [Troubleshooting](docs/troubleshooting.md) · [What changed](CHANGELOG.md) · [LLM guide](llms.txt) · [Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)

MCP Registry name: `mcp-name: io.github.NicolasSchuler/taskvoice`

<a name="project-status"></a>

taskvoice is in early development. Commands and settings may change before 1.0. See the [known limitations](docs/troubleshooting.md#known-limitations).
