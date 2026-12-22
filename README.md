<h1 align="center">
  <img src="docs/assets/taskvoice.svg" width="128" height="128" alt=""><br>
  taskvoice
</h1>

<p align="center">
  <strong>Talk to Taskwarrior.</strong><br>
  Capture tasks and searchable notes by voice or text, right from your terminal.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="docs/getting-started.md#run-the-setup-wizard">Voice setup</a> ·
  <a href="docs/README.md">Guides</a> ·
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

## Install

On macOS or Linux with [Homebrew](https://brew.sh/), install taskvoice and Taskwarrior together:

```bash
brew install NicolasSchuler/tap/taskvoice
```

Or install via Cargo (`cargo install --locked taskvoice` / `cargo binstall taskvoice`), download a `.tar.gz`, `.deb`, or `.rpm` from [GitHub Releases](https://github.com/NicolasSchuler/taskwarrior-asr/releases), use Nix, or [build from source](docs/getting-started.md#build-taskvoice) (requires [Taskwarrior](https://taskwarrior.org/) 2.x or 3.x and Rust 1.89+). See [Getting started](docs/getting-started.md) for details.

Run Taskwarrior once and answer `yes` if it asks to create `~/.taskrc`. Until that file exists, Taskwarrior cannot save anything, and neither can taskvoice. `taskvoice init` checks this and offers to do it for you.

```bash
task
```

<a name="quick-start"></a>

Open a terminal in a Git repository you work on. List its ready tasks without a microphone or model server.

```bash
taskvoice today --plain
```

Look for the project name in brackets. An empty list is fine.

<a name="more-than-quick-capture"></a>
<a name="use-it-from-your-coding-agent"></a>

## Choose how to start

- [Take the tour](docs/getting-started.md#take-the-tour) with `taskvoice try`: Review, the receipt and undo on practice tasks, with no server and without touching your own tasks.
- [Manage tasks directly](docs/daily-use.md#quick-commands-no-ai-needed) with `taskvoice add` and `taskvoice note`. Both save immediately and need no model.
- [Type a capture](docs/getting-started.md#no-microphone) with `taskvoice text`. Your language model proposes changes for Review.
- [Speak a capture](docs/getting-started.md#run-the-setup-wizard) with `taskvoice`. Connect speech-to-text and a language model first: `taskvoice init` lists servers running on this computer and common providers, and tests the connection before saving. You can also [summarize meetings](docs/meetings.md).
- [Connect a coding agent](docs/coding-agents.md) over MCP with `taskvoice install claude` (or `codex`, `gemini`, `cursor`, `vscode`, `zed`, …), or print a project brief with `taskvoice context`. Neither requires a model server in taskvoice.
- [Keep what an agent session found](docs/coding-agents.md#keep-what-a-session-found): an opt-in session-end hook proposes its findings and open tasks in the inbox for Review.

For typed or voice captures, [choose local or cloud servers](docs/connect-servers.md) and [check what they receive](docs/privacy.md#what-leaves-your-machine). The [global hotkey](docs/integrations.md#global-hotkey) and `--yes` skip Review.

To check what undo would change, run `taskvoice undo --dry-run`. It previews the newest recorded batch **across all projects**. [Undo and recovery](docs/undo-and-retry.md) explains what to check after a failed capture.

---

<a name="documentation"></a>
<a name="contributing-and-license"></a>

[All guides](docs/README.md) · [Search locally](CONTRIBUTING.md#build-and-preview-the-guides) · [Troubleshooting](docs/troubleshooting.md) · [LLM guide](llm.txt) · [Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)

MCP Registry name: `mcp-name: io.github.NicolasSchuler/taskvoice`

<a name="project-status"></a>

taskvoice is in early development. Commands and settings may change before 1.0. See the [known limitations](docs/troubleshooting.md#known-limitations).
