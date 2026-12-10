# Getting started

For new users: install taskvoice, connect it to your servers, and turn your first spoken sentence into a Taskwarrior task and a finding.

## Before you begin

You need:

- macOS or Linux. Both are tested (macOS and Ubuntu); other systems are untested.
- [Taskwarrior](https://taskwarrior.org/) 2.x or 3.x. The first section below installs it.
- Git, and a Git repository to work in. taskvoice files what you say under that repository's project.
- Rust, installed with [rustup](https://rustup.rs). The minimum version is `rust-version` in [Cargo.toml](../Cargo.toml).
- On Linux: a C compiler, `pkg-config` and the ALSA headers. The build section shows the command.
- A speech-to-text (ASR) server with an OpenAI-compatible `/audio/transcriptions` endpoint.
- An LLM server with an OpenAI-compatible `/chat/completions` endpoint. Its model must be able to reply in JSON.
- A microphone, for voice captures. You can skip it: `taskvoice text` takes typed text instead.

Not sure which servers to use? See [Connect your servers](connect-servers.md) before you start.

## Install Taskwarrior

1. Install Taskwarrior.

   On macOS:

   ```bash
   brew install task
   ```

   On Debian or Ubuntu:

   ```bash
   sudo apt install taskwarrior
   ```

2. Run it once so it creates its configuration file, `~/.taskrc`. If it asks whether to create one, answer `yes`.

   ```bash
   task
   ```

## Build taskvoice

1. Clone the repository.

   ```bash
   git clone https://github.com/NicolasSchuler/taskwarrior-asr.git
   ```

2. Go into the clone.

   ```bash
   cd taskwarrior-asr
   ```

3. Linux only: install a C compiler, `pkg-config` and the ALSA headers. On Debian or Ubuntu:

   ```bash
   sudo apt install build-essential pkg-config libasound2-dev
   ```

4. Build and install the binary. Cargo puts `taskvoice` in `~/.cargo/bin`, which rustup adds to your `PATH`.

   ```bash
   cargo install --locked --path .
   ```

5. Check that it runs.

   ```bash
   taskvoice --version
   ```

   ```text
   taskvoice 0.1.0
   ```

## Run the setup wizard

1. Start the setup wizard.

   ```bash
   taskvoice init
   ```

2. Answer its questions. Each question shows its current answer in brackets; press <kbd>Enter</kbd> to keep it. [Connect your servers](connect-servers.md) has the answers for the tested setup, for OpenAI and for local servers.

   | Section | It asks for |
   | --- | --- |
   | Speech-to-Text | Base URL, model, API key, and a language hint (leave it blank to let the server detect the language) |
   | LLM | Base URL, model and API key |
   | Microphone | A device number or name from the list it shows, or `default` |
   | Workflow | The tag that marks findings (default `finding`) |

   - For an API key, type the name of an environment variable that holds the key (recommended), paste the key itself, or leave it blank for a server that needs none (on a rerun, pressing <kbd>Enter</kbd> keeps the shown default; type `none` to clear a saved key). What you type is hidden.
   - When the LLM uses the same base URL as speech-to-text and has no key of its own yet, the wizard offers the speech-to-text key as the default.
   - Inside the Kitty terminal it also asks how overlays close and offers to add Kitty shortcuts; see [Hotkey, Kitty and shell](integrations.md).

3. If you gave an environment variable name, export the key in your shell profile (for example `~/.zshrc` or `~/.bashrc`). Replace `SERVER_API_KEY` with the name you gave and `YOUR_KEY` with the key. The wizard warns you when the variable is not set in the current shell.

   ```bash
   export SERVER_API_KEY="YOUR_KEY"
   ```

About the config file the wizard writes:

- It goes to `~/.config/taskvoice/config.toml`. If `XDG_CONFIG_HOME` is set, it goes to `$XDG_CONFIG_HOME/taskvoice/config.toml` instead, and `--config PATH` or `TASKVOICE_CONFIG` picks any other file.
- Only you can read it.
- If the file already exists, the wizard asks before rewriting it, because rewriting drops the file's comments and any keys taskvoice does not know. It refuses to touch a file it cannot parse.
- To edit settings by hand instead, see [Configuration](configuration.md).

## Check your setup

1. Run the checklist.

   ```bash
   taskvoice doctor
   ```

   It checks your configuration and Taskwarrior, listens to your microphone for a moment (say something during that check), sends a short silent clip to the speech-to-text server and a small prompt to the LLM, and looks at saved captures, the hotkey worker and integrations. It writes no tasks.

   No microphone on this machine? Run `taskvoice doctor --skip-mic` instead.

2. Fix every row marked ✗. Each one says what to change, and [Troubleshooting](troubleshooting.md) has more. Rows marked ⚠ are warnings; they do not make the check fail.

On macOS, the microphone check may trigger a permission prompt for your terminal app. Allow it, or turn it on later under System Settings → Privacy & Security → Microphone.

This passing run used the tested server setup from [Connect your servers](connect-servers.md) and `taskvoice doctor --skip-mic`. It is trimmed, and the server address is replaced with `YOUR_SERVER`. Without `--skip-mic`, the Microphone row names your input device and its signal level instead.

```text
◆ taskvoice doctor

  ✓ Configuration       using ~/.config/taskvoice/config.toml · …
  ✓ Taskwarrior         task 3.6.0 (ready) · /opt/homebrew/bin/task
  ⚠ Microphone          skipped (--skip-mic)
  ✓ ASR endpoint        transcribed a 1s test clip via https://YOUR_SERVER/v1/audio/transcriptions · model cohere-transcribe-2.0
  ✓ LLM + JSON          reachable & JSON-compliant (nanbeige4.3-3b) via https://YOUR_SERVER/v1/chat/completions
  ✓ Captures to retry   none waiting
  ✓ Hotkey worker       no hotkey captures yet (`taskvoice install hotkey` shows how to set one up)
  …
```

## Make your first capture

A capture is one voice or text input. From it, taskvoice proposes tasks and findings (notes worth keeping, such as a result or a decision) for you to approve.

1. Go to a Git repository you work in. `PATH_TO_YOUR_REPO` is any folder inside it.

   ```bash
   cd PATH_TO_YOUR_REPO
   ```

2. Start recording.

   ```bash
   taskvoice
   ```

3. Say a task and a finding, for example: "Email the reviewers by Friday. Finding: learning rate 1e-2 diverged on fp16."
4. Press <kbd>Enter</kbd> to stop. taskvoice transcribes and structures what you said, then opens the Review screen with one card per proposed item.
5. Optional: press <kbd>x</kbd> to skip an item, <kbd>t</kbd> to switch it between task and finding, or <kbd>e</kbd> to edit everything in your editor.
6. Press <kbd>Enter</kbd> to commit the items to Taskwarrior.

taskvoice prints a receipt. This one comes from a `taskvoice text` run with the same words, in a test repository named `paper`, on a Thursday (your IDs, wording and timing will differ):

```text
✓ #5  Email the reviewers  proj:paper · due:Tomorrow
◆ logged (+finding)  Learning rate 1e-2 diverged on fp16  proj:paper
  undo: taskvoice undo · 6.0s · llm 5.9s ▲
```

The last line shows how to undo the capture and how long processing took; ▲ flags a slow step (see [Troubleshooting](troubleshooting.md) if captures feel slow).

The project (`proj:`) is named after the repository; outside a Git repository, items get no project. See [How the project is chosen](projects.md#how-the-project-is-chosen). To leave Review without saving anything, press <kbd>Esc</kbd>, then <kbd>Esc</kbd> again to confirm (see [Discarding](keys.md#discarding)). More on Review: [The Review screen](capture.md#the-review-screen).

## See the result

1. List the project's tasks with Taskwarrior. Replace `PROJECT` with the name shown after `proj:` in the receipt.

   ```bash
   task project:PROJECT list
   ```

   Output from the same run (tasks 1 to 4 already existed; `[1]` counts the annotation that holds your spoken words):

   ```text
   ID Age  Project Due        Description                                  Urg
   -- ---- ------- ---------- -------------------------------------------- ----
    5    - paper   2026-12-11 Email the reviewers [1]                      10.1
    1 6s   paper              Fix the tokenizer test                          1
    2 6s   paper              Write the related-work section                  1
    3 6s   paper              Rerun the baseline on the new data split        1
    4 6s   paper              Email the co-authors about the deadline         1

   5 tasks
   ```

2. List the project's findings.

   ```bash
   taskvoice findings
   ```

   ```text
   ◆ Findings (+finding) [paper] · 1 entry

     2026-12-10  Learning rate 1e-2 diverged on fp16
   ```

Findings do not appear in `task list`: taskvoice stores each finding as a completed task tagged `+finding` (or the tag you chose in `init`).

## Undo it

1. Preview what undo would revert.

   ```bash
   taskvoice undo --dry-run
   ```

   ```text
   ⚠ dry-run: Would revert 2 item(s) from batch a67035fe via text:
     - Email the reviewers
     - Learning rate 1e-2 diverged on fp16
   ```

2. Revert it.

   ```bash
   taskvoice undo
   ```

   ```text
   ✓ Reverted 2 item(s) from batch a67035fe via text:
     - Email the reviewers
     - Learning rate 1e-2 diverged on fp16
   ```

Undo reverts the newest change first, across all projects, and running it again goes further back. It covers task changes from captures, `add`, `note`, `done`, `today`, `triage` and coding agents (MCP tools), but not file operations such as `meeting delete`, `retry --drop` or `install --apply`. Details: [Undo changes and recover failed captures](undo-and-retry.md).

## No microphone?

Type the capture instead. Review works the same way.

```bash
taskvoice text "email the reviewers by Friday"
```

Piped text has no terminal to review on, so it needs `--yes`, which commits without review. See [Captures without review](capture.md#captures-without-review).

## Update

1. Go to your clone. Replace `PATH_TO_CLONE` with the folder you cloned into.

   ```bash
   cd PATH_TO_CLONE
   ```

2. Get the latest changes.

   ```bash
   git pull
   ```

3. Rebuild and reinstall.

   ```bash
   cargo install --locked --path .
   ```

Your configuration, tasks and saved captures are kept.

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Hotkey, Kitty and shell](integrations.md)
