# Contributing

If you’re changing taskvoice, use this guide to build it, try it without touching your real tasks and [check the docs](#documentation).

The [architecture guide](docs/architecture.md) traces a command through the application and explains who owns each file. Material for contributors that is not part of the user guides lives in [docs/contributing/](docs/contributing/): the [performance measurements](docs/contributing/performance-and-test-plan.md) (how to time a change, and what earlier changes gained) and the [completed architecture migration plan](docs/contributing/architecture-plan.md). The [roadmap](docs/roadmap.md) lists ideas that are not built yet.

## Build and test

You need:

- Rust 1.89 or newer (the crate uses edition 2024).
- Taskwarrior (`task`), because many tests run it.
- On Linux, a C compiler, `cmake`, `pkg-config`, and the ALSA headers. Install them on Ubuntu with `sudo apt-get install build-essential cmake libasound2-dev pkg-config`.
- Optional: if you use Nix, `nix develop` provides the toolchain, Taskwarrior, and documentation tools via [flake.nix](flake.nix).
- For `just check`, the [documentation tools](#build-and-preview-the-guides) and `cargo machete`.

CI runs these four commands on Ubuntu and macOS. Run them before you push:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
cargo test --locked
```

If you have [just](https://just.systems/) installed, `just check` runs the full local gate (formatting, Clippy with and without microphone support, public and private Rustdoc, tests with `CI=1`, offline doc links, and unused-dependency checks). Use `just deps`, `just msrv`, and `just cov` for dependency audits, Rust 1.89 verification, and coverage.

- **Tests need Taskwarrior.** Without it, the tests that need `task` print `SKIPPED (task not installed): …` and pass. When the `CI` variable is set they fail instead, so CI never skips them. Run `CI=1 cargo test --locked` to get the same behavior locally. CI tests Taskwarrior 2 on Ubuntu (from `apt`) and Taskwarrior 3 on macOS (from Homebrew), and fails if a runner image changes either.
- **Tests never touch your real data.** The integration tests (under `tests/`, sharing `tests/support/`) run the binary in a temporary directory with its own Git repository, config file, state directory and Taskwarrior database, selected through `TASKVOICE_CONFIG`, `TASKVOICE_STATE_DIR`, `TASKRC` and `TASKDATA`, with every inherited `TASKVOICE_*` variable removed. Each test Taskwarrior configuration sets `hooks.location` to an empty directory, so your own Taskwarrior hooks never run against a test store; `TaskwarriorClient::with_isolated_store` refuses one that does not. Git runs hermetically through [`tests/support/git.rs`](tests/support/git.rs), which the crate's unit tests share: inherited `GIT_*` variables are dropped, your global and system Git configuration is ignored, and test commits use a fixed identity with signing off, so they never use your signing key. Speech-to-text and LLM servers are mocked, and no test opens the microphone. New tests must keep it that way.

For faster local feedback, [Nextest](https://nexte.st/) can schedule tests across binaries. If you have it installed, run `CI=1 cargo nextest run --locked`. Keep the regular Cargo test command above for documentation tests and CI parity.

CI also checks the minimum Rust version, runs `cargo deny`, and checks the links in the docs (see [Documentation](#documentation)). Every CI job runs on pushes to the main branch, on pull requests, and once a week:

- **The minimum Rust version.** To check it locally:

  ```bash
  rustup toolchain install 1.89.0
  cargo +1.89.0 check --locked --all-targets
  ```

- **`cargo deny`** for security advisories, licenses, duplicate crates and crate sources, configured in `deny.toml`. To check it locally:

  ```bash
  cargo install --locked cargo-deny
  cargo deny check
  ```

## Trying changes safely

Your real environment holds your real tasks and taskvoice state. Try changes in the sandbox instead, starting from the root of your clone:

1. Build your change:

   ```bash
   cargo build --release
   ```

2. Put the new binary first on your `PATH`:

   ```bash
   export PATH="$PWD/target/release:$PATH"
   ```

3. Enter the sandbox:

   ```bash
   source demo/sandbox.sh
   ```

The sandbox creates a temporary Taskwarrior database, a temporary taskvoice state directory, a temporary meetings directory (`TASKVOICE_MEETING_DIR`) and a Git repository named `paper` with a few seed tasks, and moves your shell into that repository. Notifications and latency metrics are off. Close the shell when you are done.

The sandbox still uses your normal config file, so captures reach your real servers with your real keys. Do not run `taskvoice init` or `taskvoice install … --apply` there: they would rewrite your real config, Kitty or agent configuration.

## Documentation

### Build and preview the guides

The same Markdown files serve readers on GitHub and in a searchable [mdBook](https://rust-lang.github.io/mdBook/). Use Python 3.9 or newer, mdBook and [lychee](https://lychee.cli.rs/). The versions below match the [CI workflow](.github/workflows/ci.yml).

1. Install any missing documentation tools.

   ```bash
   cargo install --locked mdbook --version 0.5.4
   cargo install --locked lychee --version 0.24.2
   ```

2. From the root of your clone, build the local site and check links and anchors. Without `just`, run `bash scripts/check-docs.sh` as CI does.

   ```bash
   just docs
   ```

3. Optional: serve only the finished site on your machine.

   ```bash
   python3 -m http.server 3000 --bind 127.0.0.1 --directory target/book/html
   ```

4. Open `http://127.0.0.1:3000/`. Check the changed pages at desktop and phone widths, in light and dark themes. Press <kbd>/</kbd> to search. Rebuild after edits and refresh the browser. Stop the server with <kbd>Ctrl</kbd>+<kbd>C</kbd>.

[The link preprocessor](scripts/book_links.py) adjusts links for each format. The [build script](scripts/check-docs.sh) packages the Markdown chapters under `docs/` alongside the HTML and copies [llms.txt](llms.txt) next to them. Both guide files are checked as Markdown. Checks run offline, so verify changed external destinations separately. Files under `target/` are generated locally. Pushing documentation changes to `master` publishes the site at <https://nicolasschuler.github.io/taskwarrior-asr/> via [the Pages workflow](.github/workflows/pages.yml).

### Where to put changes

Give each kind of fact one home.

| Fact | Where it lives |
| --- | --- |
| What taskvoice is, install and quick start | [README.md](README.md), a short landing page |
| How to do something, how it works, reference | One page in [docs/](docs/README.md). `docs/README.md` is the index |
| Product orientation and links for language models | [llms.txt](llms.txt) (the old name `llm.txt` stays as a pointer). Keep it short and point to the guides for procedures |
| Every setting and its default | [config.example.toml](config.example.toml). A test checks it against the built-in defaults and that it names every setting |
| A command's flags and examples | `taskvoice COMMAND --help`, from `src/cli.rs` |
| MCP tool arguments | The server's `tools/list` reply, from the tool table in `src/mcp/tools.rs` |
| Kitty, shell, hotkey and Antigravity snippets | `taskvoice install TARGET`, from `src/install.rs` |

### Writing a guide

- One topic, one page. Other pages give one sentence and a link to it. Add new chapters directly under `docs/` and link them in the [index](docs/README.md) and [book navigation](docs/SUMMARY.md).
- Start each page with one sentence saying who it is for and what they will be able to do, and end it with a short "Next:" line of one to three links.
- Describe behavior, not tuning constants: no seconds, counts, sizes, retry numbers or protocol codes, unless users type them or they are configurable defaults. The "Current limits" section of `docs/privacy.md` is the one exception.
- Point to `taskvoice COMMAND --help`, `taskvoice install TARGET` and the MCP `tools/list` reply instead of copying flags, snippets or schemas.
- Write procedures as numbered steps with one action each, and start optional steps with "Optional:". Commands must run as pasted, with UPPER_CASE placeholders that the text explains. Keep input and output in separate code blocks, and use real output from a sandbox run or label it "Example output".
- Write the product name as `taskvoice`, in lowercase, also at the start of a sentence and in headings.
- Put a picture where the reader needs it, with alt text that tells the same story and text around it that makes sense without it. [Re-recording the documentation pictures](#re-recording-the-documentation-pictures) explains how they are made.
- Use the glossary terms in `docs/README.md` (capture, task, finding, project, Review), American spelling, sentence-case headings and `<kbd>` for keys. Do not hard-wrap prose.
- Link between pages with relative `.md` links, and to files at the repository root with `../`. Do not use mdBook preprocessor syntax such as `{{#include}}`, because GitHub shows it as plain text.

### Vocabulary

Each thing has one name in screens, messages, `--help` and the guides.

| Say | For | Not |
| --- | --- | --- |
| save | write tasks and findings to Taskwarrior | commit, send, finish |
| discard | drop words, a recording or edits that are then gone | cancel, quit |
| leave | close a screen that loses nothing | cancel |
| wait, waiting | hide a task until a date; a capture in the inbox | defer, snooze |
| speech server | what turns a recording into words | ASR, speech-to-text server, endpoint |
| language model, language model server | what sorts words into tasks, summarizes and answers | LLM, endpoint |
| sort into tasks | what the model does with a capture | structure |
| untouched for N days | open tasks nobody changed lately | stale |
| no project | a task outside every project | global |

Setting, flag, JSON field and MCP tool names keep their spelling (`asr.base_url`, `--stale-days`, `snooze_todo`), and so do logs and files on disk. Tests check the help and every screen the terminal tests open for the old words.

Document a user-visible change in the same commit. For changes to setup or the first capture, also update [README.md](README.md) and [Getting started](docs/getting-started.md). A test checks that paths in `config.example.toml` exist.

## Releasing

Tagged releases (`vX.Y.Z`) are built and published by [the release workflow](.github/workflows/release.yml).

1. Bump `version` in [Cargo.toml](Cargo.toml) and both `version` fields in [server.json](server.json), update `Cargo.lock` if needed, and run `just check`. A test fails while the versions differ.
   Rename the "Unreleased" heading of [CHANGELOG.md](CHANGELOG.md) to the version and its date, and start a new empty "Unreleased" section. The release notes GitHub generates list pull requests; the changelog says what users notice.
2. Commit the version bump on `master`, then verify the packaged crate archive with `cargo package --locked`.
3. Create an annotated tag matching `Cargo.toml` (for example `git tag -a v0.1.0 -m "v0.1.0"`) and push both the commit and tag.
4. The release workflow verifies the tag, lints, tests, and crate archive, builds `.tar.gz` binaries for macOS (`aarch64`, `x86_64`) and Linux (`x86_64`, `aarch64`; built in an AlmaLinux 8 container by [scripts/build-linux-release.sh](scripts/build-linux-release.sh), and rejected by [scripts/check_glibc.py](scripts/check_glibc.py) if they need a newer glibc than the `libc6` version the `.deb` declares in `Cargo.toml`), generates shell completions and man pages from the built binary with [scripts/release-assets.sh](scripts/release-assets.sh) and ships them in every archive and package, builds `.deb` and `.rpm` packages on Linux, signs and notarizes the macOS binaries when [switched on](#sign-and-notarize-the-macos-binaries), generates `SHA256SUMS`, attests build provenance, and publishes the GitHub Release.
5. For stable tags (no `-` prerelease suffix), it also runs two optional publish jobs when the corresponding repository secrets are configured:
   - `HOMEBREW_TAP_TOKEN` (fine-grained PAT with `Contents: Read and write` and `Pull requests: Read and write` on `NicolasSchuler/homebrew-tap`): renders `Formula/taskvoice.rb` via [scripts/render_homebrew_formula.py](scripts/render_homebrew_formula.py) and opens or updates a pull request against `main`.
   - `CARGO_REGISTRY_TOKEN` (crates.io API token): runs `cargo publish --locked --no-verify`. The verify job has already built the same archive, and building it again would run the dependencies' build scripts with the token in their environment.

If any job before the GitHub Release fails or is cancelled, nothing is published. [scripts/test_release_conditions.py](scripts/test_release_conditions.py) checks these job conditions in CI.

### Sign and notarize the macOS binaries

Signing is off by default, and the macOS archives are then published unsigned. When it is on, the `macos-sign` job signs and notarizes both macOS binaries on a fresh runner for tag runs only, and no release is published unless Apple accepts them. You need an Apple Developer Program membership.

1. In the repository's **Settings → Environments**, create an environment named `macos-signing`.
2. Under **Deployment branches and tags**, choose **Selected branches and tags** and add a tag rule `v*`.
3. Under **Required reviewers**, add yourself.
4. Add the six environment secrets that [scripts/macos-sign-notarize.sh](scripts/macos-sign-notarize.sh) lists: the "Developer ID Application" certificate with its private key as a base64-encoded `.p12` file, its password and identity name, and an App Store Connect API key for `notarytool` with its key ID and issuer ID. Store them in the environment, not as repository secrets. For example:

   ```bash
   base64 -i developer-id.p12 | gh secret set APPLE_CERTIFICATE_P12_BASE64 --env macos-signing
   ```

5. Switch signing on with a repository variable.

   ```bash
   gh variable set MACOS_SIGNING --body true
   ```

6. At the next tag, approve the `macos-sign` deployment. If it fails or you reject it, the release stops; fix the cause and re-run the failed jobs.
7. Once a signed release is out, remove the [macOS quarantine workaround](docs/getting-started.md#macos-blocks-the-downloaded-binary) from the guide.

To switch signing off again, delete the variable or set it to `false`.

### List taskvoice in the MCP Registry and on taskwarrior.org

[server.json](server.json) describes taskvoice for the [MCP Registry](https://registry.modelcontextprotocol.io/) as the crates.io package `taskvoice`, started with `taskvoice mcp`. The registry accepts it only if the README of that version on crates.io contains the line `mcp-name: io.github.NicolasSchuler/taskvoice`, so publish after a release that includes it.

1. Release a version as above, including the crates.io publish.
2. Install the registry's publishing tool.

   ```bash
   brew install mcp-publisher
   ```

3. Sign in with the GitHub account that owns the `io.github.NicolasSchuler` namespace.

   ```bash
   mcp-publisher login github
   ```

4. From the root of a checkout of the release tag, publish `server.json`.

   ```bash
   mcp-publisher publish
   ```

5. Check the entry.

   ```bash
   curl "https://registry.modelcontextprotocol.io/v0.1/servers?search=io.github.NicolasSchuler/taskvoice"
   ```

6. Once: add the repository topics. The [taskwarrior.org tools page](https://taskwarrior.org/tools/) lists GitHub repositories with the `taskwarrior` topic.

   ```bash
   gh repo edit NicolasSchuler/taskwarrior-asr --add-topic taskwarrior,mcp,mcp-server,voice,speech-to-text
   ```

Repeat steps 3 to 5 after each later release.

<a name="re-recording-the-readme-demo"></a>

## Re-recording the documentation pictures

The pictures in `docs/assets/` show taskvoice in a terminal 78 columns wide. [demo/record-docs.sh](demo/record-docs.sh) makes all of them again. It never opens a microphone and uses no real servers:

- **Live:** the real taskvoice and Taskwarrior in a [sandbox](#trying-changes-safely) per picture, driven by keystrokes in tmux and recorded with asciinema. [demo/mock-server.py](demo/mock-server.py) stands in for the speech-to-text server and the language model on `127.0.0.1` and returns fixed answers, and captures read a synthetic WAV file.
- **Simulated:** the microphone and meeting screens cannot be recorded without a microphone. Test-only code (`src/ui/views/doc_frames.rs` and `src/meeting/doc_frames.rs`) draws them with taskvoice's own view functions from made-up sound levels, words and summary. Say so wherever such a picture appears.

| Picture | Shows | Made | Used in |
| --- | --- | --- | --- |
| `hero.gif` | A voice memo, Review with a due date changed by <kbd>Tab</kbd>, the receipt and `task list` | Live | README, [Capture](docs/capture.md) |
| `recording.gif` | The recording screen, transcribing and structuring | Simulated | [Getting started](docs/getting-started.md#make-your-first-capture) |
| `review.gif` | <kbd>Tab</kbd> edit, <kbd>u</kbd> undo, <kbd>Space</kbd> skip, commit | Live | [Capture](docs/capture.md#the-review-screen) |
| `inbox.png` | `import` and `inbox --list` | Live | [Capture](docs/capture.md#review-captures-later-the-inbox) |
| `today.gif` | Details, start, done and undo in Today | Live | [Tasks and findings](docs/daily-use.md#pick-what-to-work-on) |
| `triage.png` | A Triage card after raising a priority | Live | [Tasks and findings](docs/daily-use.md#revisit-neglected-tasks) |
| `ask.png` | An answer with its sources | Live, cut before the last line | [Tasks and findings](docs/daily-use.md#check-the-sources-of-an-answer) |
| `undo.png` | `undo --dry-run`, then `undo` | Live | [Undo and retry](docs/undo-and-retry.md#preview-and-undo) |
| `meeting.gif` | The end of a meeting recording, then the summary card | Simulated | [Meetings](docs/meetings.md#record-a-meeting-live) |

To make them again:

1. Install [asciinema](https://asciinema.org/) 3, [agg](https://github.com/asciinema/agg), tmux, ffmpeg and Python 3, and build a release binary.

   ```bash
   cargo build --release --locked
   ```

2. Record every picture, or name some, such as `hero today`. The script also runs `cargo test` once for the simulated ones. On Linux, set `AGG_FONT` to a monospace font you have, such as `"DejaVu Sans Mono"`.

   ```bash
   demo/record-docs.sh target/doc-pictures
   ```

3. Look at each picture. For a GIF, look at frames, for example one every two seconds on one sheet:

   ```bash
   ffmpeg -i target/doc-pictures/today.gif \
     -vf "fps=1/2,scale=600:-1,tile=2x5" -frames:v 1 target/doc-pictures/today-sheet.png
   ```

   Check that the text is readable at 760 pixels wide, that nothing is cut off, and that only the made-up example data appears: no real names, paths, hosts or keys. Keep each GIF below about 300 KB.
4. Copy the pictures you checked to `docs/assets/`. If what a picture shows changed, update its alt text and the sentence beside it in the same commit: both should tell the same story as the picture, so the page makes sense without it.

The script writes only under the output folder, starts one stand-in server and one tmux server, and stops both when it ends.

Next: [docs/README.md](docs/README.md) · [config.example.toml](config.example.toml)
