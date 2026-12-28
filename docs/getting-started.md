# Getting started

Install taskvoice on macOS or Linux, take a tour on practice tasks and add a first task. None of that needs a server. Then choose whether to type or speak your captures.

[Quick start](#quick-start) · [Tour](#take-the-tour) · [Type](#no-microphone) · [Speak](#run-the-setup-wizard) · [Other ways to install](#other-ways-to-install) · [Connect an agent](coding-agents.md)

<a name="install-taskvoice"></a>
<a name="check-your-project"></a>
<a name="save-a-task-directly"></a>

## Quick start

You need macOS or Linux, Git and [Taskwarrior](https://taskwarrior.org/) 2.x or 3.x. Homebrew installs Taskwarrior for you. None of these steps needs a microphone or a server.

1. Install taskvoice and Taskwarrior. For packages, Cargo, Nix or a build from source, see [Other ways to install](#other-ways-to-install).

   ```bash
   brew install NicolasSchuler/tap/taskvoice
   ```

2. <a name="take-the-tour"></a>Take the tour. It shows Review, the receipt and undo on practice tasks.

   ```bash
   taskvoice try
   ```

   Press <kbd>Enter</kbd> to save what it proposes, then <kbd>Enter</kbd> again to undo it. The tour never touches your own tasks or settings, sends nothing, and deletes its practice tasks when it ends. It closes with two commands that work on your own tasks right away, `taskvoice add` and `taskvoice today`. The next steps use them.

3. Run Taskwarrior once. If it asks to create `~/.taskrc`, answer `yes`. Until that file exists, neither Taskwarrior nor taskvoice can save anything.

   ```bash
   task
   ```

4. Go to a Git repository you work on. Replace `REPOSITORY` with its folder. taskvoice files tasks under the repository's name as the Taskwarrior project.

   ```bash
   cd REPOSITORY
   ```

5. Add your first task. `add` saves it at once.

   ```bash
   taskvoice add "Send the draft" --due tomorrow
   ```

   In the demo repository `paper`, the receipt reads:

   ```text
   ✓ #5  Send the draft  proj:paper  due:Thu Dec 24 · tomorrow
     undo: taskvoice undo
   ```

6. See your open tasks. The heading names the project, such as `[paper] · 5 open`. Outside Git the list covers all projects. Press <kbd>q</kbd> to leave.

   ```bash
   taskvoice today
   ```

7. Optional: take the task back. `taskvoice undo` reverts the newest change made with taskvoice, in any project, without asking ([Undo and retry](undo-and-retry.md#preview-and-undo)).

   ```bash
   taskvoice undo
   ```

`taskvoice note "TEXT"` saves a [finding](daily-use.md#save-a-note), a searchable note that stays out of your open tasks. To pick another project, add `-p PROJECT` ([How the project is chosen](projects.md#how-the-project-is-chosen)).

## Choose what comes next

| I want to… | What I need | Start here |
| --- | --- | --- |
| Turn a typed sentence into proposed tasks | A language model | [No microphone?](#no-microphone) |
| Speak and review a capture | A microphone, a speech server and a language model | [Run the setup wizard](#run-the-setup-wizard) |
| Let a coding agent read and change my tasks | An MCP client | [Connect your agent](coding-agents.md#connect-your-agent) |
| Plan my day and find saved notes | Nothing more | [Tasks and findings](daily-use.md) |

## No microphone?

Typed capture needs a language model that sorts a sentence into tasks. It needs no speech server.

1. Run `taskvoice init` and choose typed text only, or [set up the language model by hand](connect-servers.md#text-only-setup).
2. Type a capture in a terminal.

   ```bash
   taskvoice text "Email the reviewers by Friday. The editor needs a PDF."
   ```

3. [Review the suggestions](#review-your-capture). If taskvoice says that the language model's reply could not be used, [check the model](troubleshooting.md#every-capture-becomes-one-task-with-your-raw-words).

`taskvoice doctor` passes without a speech server: it leaves out what you have not set up. For text from a pipe or script, see [running without a terminal](scripting.md#running-without-a-terminal).

## Run the setup wizard

`taskvoice init` sets up the servers and the microphone. Its answers are ready to accept: <kbd>Enter</kbd> takes the one shown, <kbd>Esc</kbd> goes back one question, and <kbd>Ctrl</kbd>+<kbd>C</kbd> leaves. Nothing is written before the last question. Not sure which servers to use? [Connect your servers](connect-servers.md) describes some, and [Privacy](privacy.md#what-leaves-your-machine) says what each one receives.

1. Start the wizard.

   ```bash
   taskvoice init
   ```

2. Choose how you will capture: voice and typed text, typed text only (no speech server), or coding agents only (no servers at all).
3. Choose the server of the language model. The menu starts with servers already running on this computer. Common providers follow, then "Another server" for any address. If you have none yet, choose "Skip for now and add tasks by hand"; when nothing runs on this computer, <kbd>Enter</kbd> does that.
4. Choose the model. A server running on this computer lists the ones it has.
5. For a server elsewhere, enter its key: the name of an environment variable that holds it, or the key itself, which is not shown. For a server on this computer, the wizard asks only if the server wants a key.
6. The wizard tests the server: at once on this computer, elsewhere after you agree. The test sends none of your text. If it fails, choose the server again, skip it, or save it anyway.
7. For voice, do the same for the speech server. "The language model's server" reuses that address and key. Then choose the microphone.
8. Check the summary and press <kbd>Enter</kbd> to save.

The wizard ends with the command to try next. "Not ready yet" means that a server you saved failed its test. It names what to change, and `taskvoice doctor` checks again.

- If you named an environment variable for a key, [set it in the shell](connect-servers.md#where-api-keys-go) that runs taskvoice.
- If Taskwarrior has no configuration file yet, the wizard offers to let `task` create it after saving.
- In Kitty, it also offers [overlay shortcuts](integrations.md#kitty-overlay).
- You can run it again at any time. It asks before it updates an existing [configuration file](configuration.md#the-config-file), changes only the settings you answer differently, and keeps your comments.
- Other settings, such as the language you speak or the tag for findings, are in [`taskvoice config`](configuration.md#create-or-edit-the-file).

## Check your setup

1. Run the checks and say a few words when the microphone is tested. On macOS, allow your terminal to use the microphone when asked.

   ```bash
   taskvoice doctor
   ```

2. If there are problems, follow **Next steps** at the end. Each step names the command to run. [Troubleshooting](troubleshooting.md) covers common causes.

`doctor` shows only what needs attention and counts the rest. A ✗ is a failure and a ⚠ a warning; ○ counts parts that were skipped or that you have not set up. In this example output, the language model is not running:

```text
◆ taskvoice doctor

  ✗ Language model      connection refused by 127.0.0.1:8080

  ✓ 5 checks passed
  ○ 3 skipped or not set up

Next steps
  • Language model: start your local server, or correct the port in `llm.base_url`
    taskvoice config set llm.base_url ADDRESS

Every check: `taskvoice doctor --all`
```

The microphone check stays on your computer. The server checks send a short silent clip and a one-line test prompt. No tasks change.

## Make your first capture

1. [Check the project](#check-your-project) in the terminal where you want to work.
2. Start the microphone.

   ```bash
   taskvoice
   ```

3. Say something like “Email the reviewers by Friday. The editor needs a PDF.”
4. Press <kbd>Enter</kbd> to stop. The speech server turns the recording into words, and the language model sorts them into tasks and findings.

![taskvoice in the paper repository: the recording screen shows moving bars for the sound level, the time and the keys Enter review, Space pause and Esc discard. After about five seconds it moves on to Transcribing with whisper-large-v3, then shows the words, Send the draft tomorrow. The editor needs a PDF. I finished the figures., above Sorting into tasks with qwen3-8b.](assets/recording.gif)

The recording shows these steps with simulated microphone input. The line at the top names the step, with the repository on the right, and Review opens next.

### Review your capture

1. Check the text and due date on each card. A finding is a note you can look up later. A card names a project only when it is not this repository's.
2. Optional: select a card with <kbd>↑</kbd> and <kbd>↓</kbd>. <kbd>Space</kbd> skips it and <kbd>e</kbd> [changes it in place](capture.md#change-an-item). <kbd>?</kbd> lists every key.
3. Press <kbd>Enter</kbd> to save every unskipped item. To leave without saving, press <kbd>Esc</kbd>, then <kbd>y</kbd> ([Discarding](keys.md#discarding)).

By default, new tasks and findings can include your original words as an [annotation](capture.md#transcript-annotations). Press <kbd>E</kbd> to edit or remove that text before saving.

## See the result

Check the receipt for the task ID, project and any warnings. This example output is shortened. The exact wording depends on your model.

```text
✓ #5  Email the reviewers  proj:paper  due:Fri Dec 11 · in 3d
◆ logged (+finding)  The editor needs a PDF  proj:paper
  undo: taskvoice undo
```

1. List your tasks again.

   ```bash
   taskvoice today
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

1. Preview what undo would reverse: the newest change in any project.

   ```bash
   taskvoice undo --dry-run
   ```

2. Only if the preview matches the changes you want to reverse, run the following command. It acts without asking again.

   ```bash
   taskvoice undo
   ```

If you discarded the capture or the receipt says undo is unavailable, the preview may show an earlier change. See [Preview and undo](undo-and-retry.md#preview-and-undo) before proceeding.

## Other ways to install

taskvoice runs on macOS and Linux only: a build for another system, such as Windows, stops with a compile error. The project tests on macOS and Ubuntu. On Windows, WSL2 runs Linux binaries and works for typed captures, direct commands, `--file` audio and MCP; live microphone capture and desktop hotkeys depend on WSL audio and windowing setup and are untested.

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

Your settings, tasks and saved captures carry over between versions. Read [what changed](../CHANGELOG.md) first.

- **Homebrew:** `brew upgrade NicolasSchuler/tap/taskvoice`
- **Cargo:** `cargo install --locked taskvoice` (or `cargo binstall taskvoice`)
- **Nix:** `nix profile upgrade taskvoice`
- **From source:** in your clone, run `git pull` followed by `cargo install --locked --path .`

Next: [Capture and review](capture.md) · [Daily commands](daily-use.md) · [Hotkey, terminals and shell](integrations.md)
