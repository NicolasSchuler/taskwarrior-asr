# Getting started

Install taskvoice on macOS or Linux, take a tour on practice tasks, add a first task without any model server, then choose whether to type or speak your captures.

[Quick start](#quick-start) · [Tour](#take-the-tour) · [Type](#no-microphone) · [Speak](#run-the-setup-wizard) · [Other ways to install](#other-ways-to-install) · [Connect an agent](coding-agents.md)

<a name="install-taskvoice"></a>
<a name="check-your-project"></a>
<a name="save-a-task-directly"></a>

## Quick start

You need macOS or Linux, Git and [Taskwarrior](https://taskwarrior.org/) 2.x or 3.x. Homebrew installs Taskwarrior for you. None of these steps needs a microphone or a model server.

1. Install taskvoice and Taskwarrior. For packages, Cargo, Nix or a build from source, see [Other ways to install](#other-ways-to-install).

   ```bash
   brew install NicolasSchuler/tap/taskvoice
   ```

2. <a name="take-the-tour"></a>Take the tour. It shows Review, the receipt and undo on two practice tasks, in a terminal, before you set anything up.

   ```bash
   taskvoice try
   ```

   Press <kbd>Enter</kbd> to save what it proposes, then <kbd>Enter</kbd> again to undo it. The tour never reads or changes your own tasks, settings or `TASKVOICE_*` variables, and sends nothing anywhere. Its practice tasks live in a folder in the system's temporary directory, deleted when the tour ends, also after <kbd>Ctrl</kbd>+<kbd>C</kbd> or a closed terminal; if the tour is killed first, the next `taskvoice try` deletes it.

3. Run Taskwarrior once. If it asks to create `~/.taskrc`, answer `yes`. Until that file exists, neither Taskwarrior nor taskvoice can save anything.

   ```bash
   task
   ```

4. Go to a Git repository you work on. Replace `REPOSITORY` with its folder. taskvoice files tasks under the repository's name as the Taskwarrior project.

   ```bash
   cd REPOSITORY
   ```

5. Add a task. `add` saves it at once, without a model.

   ```bash
   taskvoice add "Send the draft" --due tomorrow
   ```

   In the demo repository `paper`, the receipt reads:

   ```text
   ✓ #5  Send the draft  proj:paper  due:Wed Dec 23 · tomorrow
     undo: taskvoice undo
   ```

6. List the tasks you can work on now. The heading names the project in brackets, such as `[paper] · 5 ready`, and the new task is in the list. Outside Git the list covers all projects.

   ```bash
   taskvoice today --plain
   ```

7. Optional: take the task back. `taskvoice undo` reverts the newest change taskvoice recorded, in any project, without asking ([Undo and retry](undo-and-retry.md#preview-and-undo)).

   ```bash
   taskvoice undo
   ```

`taskvoice note "TEXT"` saves a [finding](daily-use.md#save-a-note), a searchable note that stays out of your open tasks. To pick another project, add `-p PROJECT` ([How the project is chosen](projects.md#how-the-project-is-chosen)).

## Choose what comes next

| I want to… | What I need | Start here |
| --- | --- | --- |
| Turn a typed sentence into proposed tasks | A language model | [No microphone?](#no-microphone) |
| Speak and review a capture | A microphone, speech-to-text and a language model | [Run the setup wizard](#run-the-setup-wizard) |
| Let a coding agent read and change my tasks | An MCP client | [Connect your agent](coding-agents.md#connect-your-agent) |
| Plan my day and find saved notes | Nothing more | [Tasks and findings](daily-use.md) |

## No microphone?

Typed capture uses a language model to interpret a sentence. It skips speech-to-text.

1. Run `taskvoice init` and choose typed text only, or [connect the language model by hand](connect-servers.md#text-only-setup). If it is already configured, continue below.
2. Run this in an interactive terminal.

   ```bash
   taskvoice text "Email the reviewers by Friday. The editor needs a PDF."
   ```

3. [Review the suggestions](#review-your-capture). If you see the whole sentence as one task with a warning, [check the model response](troubleshooting.md#every-capture-becomes-one-task-with-your-raw-words).

> **`taskvoice doctor` passes without speech-to-text.** With only `[llm]` set up, it marks the speech-to-text server and the microphone ○ as not set up instead of failing. Piped text needs `--yes`, which skips Review. See [running without a terminal](scripting.md#running-without-a-terminal).

## Run the setup wizard

For voice capture you need a microphone, speech-to-text and a language model that can return JSON. [Choose compatible servers](connect-servers.md) and [check what they receive](privacy.md#what-leaves-your-machine) before recording.

1. Start the wizard.

   ```bash
   taskvoice init
   ```

2. Choose how you will capture: voice and typed text, typed text only (no speech-to-text server), or coding agents only (no server at all).
3. Choose the language model's server. The menu lists servers that answer on this computer's usual ports (Ollama, LM Studio, llama.cpp, vLLM, speaches, Jan and others), common local and cloud providers, and "Another server" for any address. The wizard looks only at `127.0.0.1`, only once it reaches this question, and sends no key. See [Presets](connect-servers.md#presets-in-taskvoice-init) for what each provider fills in.
4. Choose the model. For a server found on this computer, pick one from the list it reports.
5. Enter the key, if the server needs one: the name of an environment variable that holds it, or the key itself (input is hidden). <kbd>Enter</kbd> keeps the shown value and `none` removes it. Choosing another server never keeps the old server's key.
6. Test the connection. A server found on this computer is tested at once; any other only after you agree. The test sends a fixed one-line prompt (or one second of silence for speech-to-text) and none of your text. If it fails, you can keep the settings anyway or choose the server again.
7. For voice, do the same for speech-to-text ("The language model's server" reuses the address and key), then the language hint and the microphone.
8. Choose the finding tag. Keeping `finding` makes the examples below work unchanged. In Kitty, the wizard also offers [overlay shortcuts](integrations.md#kitty-overlay).
9. Check the summary and save. Nothing is written before this step; <kbd>Esc</kbd> goes back one question and <kbd>Ctrl</kbd>+<kbd>C</kbd> leaves without saving.

If you named an environment variable, set it in the shell that will run taskvoice. [Connect your servers](connect-servers.md#where-api-keys-go) explains how. When Taskwarrior has no configuration file yet, the wizard says so and, if you agree, lets `task` create it after saving.

The wizard writes a private [configuration file](configuration.md#the-config-file). On an existing file it asks first and then changes only the settings you answered differently, keeping comments and other settings. It refuses to rewrite an unparseable file.

## Check your setup

1. Run the checklist and say a few words during the microphone check. On macOS, allow your terminal to access the microphone when prompted.

   ```bash
   taskvoice doctor
   ```

2. Check any row marked ✗. **Next steps** under the table says what to do about each one, with the command to run. A ⚠ marks a warning, and ○ a part that was skipped or that you have not set up. [Troubleshooting](troubleshooting.md) covers common causes.

The microphone check measures your input locally. The server checks send a short silent clip and a small test prompt. They make no task changes.

<details>
<summary>What does a successful check look like?</summary>

This excerpt from a run with `--skip-mic` omits the server address and shortens the details.

```text
✓ Configuration       …
✓ Taskwarrior         task 3.6.0 (ready) …
○ Microphone          skipped (--skip-mic)
✓ ASR endpoint        transcribed …
✓ LLM + JSON          reachable & JSON-compliant …
✓ Captures to retry   none waiting
```

</details>

## Make your first capture

1. [Check the project](#check-your-project) in the terminal where you want to work.
2. Start the microphone.

   ```bash
   taskvoice
   ```

3. Say something like “Email the reviewers by Friday. The editor needs a PDF.”
4. Press <kbd>Enter</kbd> to stop recording and send the audio for transcription. The language model proposes changes based on the transcript and your task context.

![taskvoice in the paper repository: the recording screen shows a moving waveform, a level meter, a timer and the keys Enter send, Space pause and Esc/q cancel. After about five seconds it moves on to Transcribing with whisper-large-v3, then shows the transcript, Send the draft tomorrow. The editor needs a PDF. I finished the figures., above Structuring with qwen3-8b.](assets/recording.gif)

The recording shows these steps with simulated microphone input. The steps at the top move from `REC` to `Transcribe` and `Structure`, with the repository on the right, and Review opens next.

### Review your capture

1. Check the task, due date and project on each card. A finding is a note you can look up later.
2. Optional: use <kbd>↑</kbd> and <kbd>↓</kbd> to select a card. With several cards, <kbd>Space</kbd> skips one. Press <kbd>Tab</kbd> to [change a card's title, dates, priority, project or tags](capture.md#change-an-item) in place, <kbd>u</kbd> to undo, or <kbd>e</kbd> to [edit the draft](capture.md#edit-everything-in-your-editor). <kbd>?</kbd> lists every key.
3. Press <kbd>Enter</kbd> to save every unskipped item. To leave without saving, press <kbd>Esc</kbd>, then <kbd>y</kbd> ([Discarding](keys.md#discarding)).

By default, new tasks and findings can include your original words as an [annotation](capture.md#transcript-annotations). You can edit or remove that text in the draft before saving.

## See the result

Check the receipt for the task ID, project and any warnings. This example output is shortened. The exact wording depends on your model.

```text
✓ #5  Email the reviewers  proj:paper  due:Fri Dec 11 · in 3d
◆ logged (+finding)  The editor needs a PDF  proj:paper
  undo: taskvoice undo
```

1. List your tasks again.

   ```bash
   taskvoice today --plain
   ```

2. Optional: check your open tasks in Taskwarrior itself. Replace `PROJECT` with the name after `proj:` on your receipt.

   ```bash
   task project:PROJECT list
   ```

3. If you saved a finding, look it up separately. It is stored as a completed task with your finding tag, so it stays out of the open list.

   ```bash
   taskvoice findings
   ```

## Undo it

1. Preview what undo would reverse: the newest recorded change in any project.

   ```bash
   taskvoice undo --dry-run
   ```

2. Only if the preview matches the changes you want to reverse, run the following command. It acts without asking again.

   ```bash
   taskvoice undo
   ```

If you discarded the capture or the receipt says undo is unavailable, the preview may show an earlier change. See [Preview and undo](undo-and-retry.md#preview-and-undo) before proceeding.

## Other ways to install

taskvoice runs on macOS and Linux only: a build for another system, such as Windows, stops with a compile error. The project tests on macOS and Ubuntu.

### Prebuilt binaries, `.deb` and `.rpm`

Download the archive or package for your platform from [GitHub Releases](https://github.com/NicolasSchuler/taskwarrior-asr/releases) and verify it against `SHA256SUMS`. The Linux archives and packages need glibc 2.28 or newer, which Debian 10, Ubuntu 20.04, RHEL 8 and later releases have. Replace `VERSION` with the release number (for example `0.2.0`) and `ARCH` with your package architecture (`amd64` or `arm64` for `.deb`; `x86_64` or `aarch64` for `.rpm`).

- **Debian or Ubuntu (`.deb`):** `sudo apt install ./taskvoice_VERSION-1_ARCH.deb` (installs Taskwarrior and ALSA libraries automatically).
- **Fedora, RHEL or openSUSE (`.rpm`):** `sudo dnf install ./taskvoice-VERSION-1.ARCH.rpm` (or `sudo zypper install ./taskvoice-VERSION-1.ARCH.rpm` on openSUSE).
- **Tarballs (`.tar.gz`):** extract `taskvoice` onto your `PATH` and [install Taskwarrior](#install-taskwarrior) if needed.

Optional: check that a file was built by this repository's release workflow. This needs the [GitHub CLI](https://cli.github.com/). Replace `FILE` with the name of the archive or package you downloaded.

```bash
gh attestation verify FILE --repo NicolasSchuler/taskwarrior-asr
```

#### macOS blocks the downloaded binary

The macOS binaries aren't notarized by Apple. If a browser downloaded the tarball, macOS refuses to run `taskvoice` and says it can't verify the developer. Homebrew and Cargo installs aren't affected.

1. Check the archive against `SHA256SUMS`, and optionally with `gh attestation verify` as above.
2. In the folder you extracted, remove the quarantine flag from the binary.

   ```bash
   xattr -d com.apple.quarantine taskvoice
   ```

### Cargo or `cargo-binstall`

Install [Taskwarrior](#install-taskwarrior) first. On Linux, compiling from source also needs the C/ALSA headers from [Build taskvoice](#build-taskvoice); `cargo-binstall` downloads the prebuilt release binary instead.

```bash
cargo install --locked taskvoice
```

Or with [cargo-binstall](https://github.com/cargo-bins/cargo-binstall):

```bash
cargo binstall taskvoice
```

### Nix

Try taskvoice without installing:

```bash
nix run github:NicolasSchuler/taskwarrior-asr -- --version
```

Or add taskvoice (with Taskwarrior included) to your profile:

```bash
nix profile install github:NicolasSchuler/taskwarrior-asr#taskvoice
```

### Install Taskwarrior

Homebrew, the `.deb` and `.rpm` packages and Nix install Taskwarrior with taskvoice. For the other methods, skip this if `task` already works in your terminal.

1. Install Taskwarrior with the command for your system.

   **macOS with Homebrew**

   ```bash
   brew install task
   ```

   **Debian or Ubuntu**

   ```bash
   sudo apt install taskwarrior
   ```

2. Run Taskwarrior once. If it asks to create `~/.taskrc`, answer `yes`.

   ```bash
   task
   ```

### Build taskvoice

Building needs [Rust](https://rustup.rs) 1.89 or newer, as listed in [Cargo.toml](../Cargo.toml).

1. On Linux, install a C compiler, `cmake`, `pkg-config` and the ALSA headers. On Debian or Ubuntu, use the following command.

   ```bash
   sudo apt install build-essential \
     cmake pkg-config libasound2-dev
   ```

2. Clone the repository.

   ```bash
   git clone https://github.com/NicolasSchuler/taskwarrior-asr.git
   ```

3. Enter the clone.

   ```bash
   cd taskwarrior-asr
   ```

4. Install the binary. Cargo puts `taskvoice` in `~/.cargo/bin`, which rustup adds to your `PATH`.

   ```bash
   cargo install --locked --path .
   ```

   Optional: on a machine without a microphone, such as a server that only runs the MCP server, add `--no-default-features`. That build needs no ALSA headers; it reads audio files and typed text, and reports that recording is unavailable.

5. Check that the command prints a version number.

   ```bash
   taskvoice --version
   ```

## Update

Your settings, tasks and saved captures carry over between versions. Read [what changed](../CHANGELOG.md) first: some keys and defaults are different from 0.1.1.

- **Homebrew:** `brew upgrade NicolasSchuler/tap/taskvoice`
- **Cargo:** `cargo install --locked taskvoice` (or `cargo binstall taskvoice`)
- **Nix:** `nix profile upgrade taskvoice`
- **From source:** in your clone, run `git pull` followed by `cargo install --locked --path .`

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Hotkey, terminals and shell](integrations.md)
