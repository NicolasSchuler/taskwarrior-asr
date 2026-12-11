# Contributing

For anyone changing taskvoice's code or docs: build and test it, try changes without touching your real tasks, and keep the docs accurate.

The [architecture guide](docs/architecture.md) traces a command through the application and explains who owns each file. The [implementation plan](docs/architecture-plan.md) covers the migration order and regression checks.

The [performance and test plan](docs/performance-and-test-plan.md) covers query costs, regression cases, and how to measure improvements.

## Build and test

You need:

- Rust 1.89 or newer (the crate uses edition 2024).
- Taskwarrior (`task`), because many tests run it.
- On Linux, a C compiler and the ALSA headers: `sudo apt-get install build-essential libasound2-dev pkg-config`.

CI runs these three commands on Ubuntu and macOS. Run them before you push:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

- **Tests need Taskwarrior.** Without it, the tests that need `task` print `SKIPPED (task not installed): …` and pass. When the `CI` variable is set they fail instead, so CI never skips them. Run `CI=1 cargo test --locked` to get the same behavior locally.
- **Tests never touch your real data.** The integration tests (under `tests/`, sharing `tests/support/`) run the binary in a temporary directory with its own Git repository, config file, state directory and Taskwarrior database, selected through `TASKVOICE_CONFIG`, `TASKVOICE_STATE_DIR`, `TASKRC` and `TASKDATA`, with every inherited `TASKVOICE_*` variable removed. Speech-to-text and LLM servers are mocked, and no test opens the microphone. New tests must keep it that way.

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

Each kind of fact has one home:

| Fact | Where it lives |
| --- | --- |
| What taskvoice is, install and quick start | [README.md](README.md), a short landing page |
| How to do something, how it works, reference | One page in [docs/](docs/README.md); `docs/README.md` is the index |
| Every setting and its default | [config.example.toml](config.example.toml). A test checks it against the built-in defaults and that it names every setting |
| A command's flags and examples | `taskvoice COMMAND --help`, from `src/cli.rs` |
| MCP tool arguments | The server's `tools/list` reply, from `tool_definitions` in `src/mcp/arguments.rs` |
| Kitty, shell, hotkey and Antigravity snippets | `taskvoice install TARGET`, from `src/install.rs` |

Writing rules for `docs/` pages:

- One topic, one page. Other pages give one sentence and a link to it.
- Start each page with one sentence saying who it is for and what they will be able to do, and end it with a short "Next:" line of one to three links.
- Describe behavior, not tuning constants: no seconds, counts, sizes, retry numbers or protocol codes, unless users type them or they are configurable defaults. The "Current limits" section of `docs/privacy.md` is the one exception.
- Point to `taskvoice COMMAND --help`, `taskvoice install TARGET` and the MCP `tools/list` reply instead of copying flags, snippets or schemas.
- Write procedures as numbered steps with one action each, and start optional steps with "Optional:". Commands must run as pasted, with UPPER_CASE placeholders that the text explains. Keep input and output in separate code blocks, and use real output from a sandbox run or label it "Example output".
- Use the glossary terms in `docs/README.md` (capture, task, finding, project, Review), American spelling, sentence-case headings and `<kbd>` for keys. Do not hard-wrap prose.
- Link between pages with relative `.md` links, and to files at the repository root with `../`. Do not use mdBook preprocessor syntax such as `{{#include}}`, because GitHub shows it as plain text.

Checklist: User-visible change? Update its docs page in the same commit; if it changes setup or the first capture, also README.md and docs/getting-started.md.

CI checks relative links and `#anchors` between the Markdown files offline (a unit test checks that doc paths mentioned in `config.example.toml` exist). Run the same link check with [lychee](https://lychee.cli.rs/) before you push a docs change:

```bash
lychee --offline --include-fragments README.md CONTRIBUTING.md docs
```

## Re-recording the README demo

You need [asciinema](https://asciinema.org/) and [agg](https://github.com/asciinema/agg).

1. In a terminal at the root of your clone, remember its path:

   ```bash
   REPO=$PWD
   ```

2. Enter the sandbox, so the recording shows only demo tasks:

   ```bash
   source demo/sandbox.sh
   ```

3. Start recording. The sandbox's `demo.bashrc` gives the recorded shell a plain `$` prompt, so your own prompt (which may show your user or host name) stays out, and it ends the recording as soon as your first command finishes. The 19-row window is just tall enough for three Review cards. The recording stays in the throwaway sandbox folder, outside the repository:

   ```bash
   asciinema rec -f asciicast-v2 --window-size 100x19 --idle-time-limit 1 --command "bash --rcfile $TASKVOICE_SANDBOX/demo.bashrc" "$TASKVOICE_SANDBOX/demo.cast"
   ```

4. Run `taskvoice`, speak, press <kbd>Enter</kbd> to stop, review, and press <kbd>Enter</kbd> to save. The recording stops on the receipt.
5. Render the GIF. Use a font that has the ✓ glyph (Menlo on macOS; on Linux, for example, DejaVu Sans Mono):

   ```bash
   agg --font-family Menlo --font-size 20 --idle-time-limit 1 --speed 1.25 --last-frame-duration 4 "$TASKVOICE_SANDBOX/demo.cast" "$REPO/docs/assets/demo.gif"
   ```

6. Open the GIF at the size the README shows it (800 pixels wide). Check that it lasts about 20 seconds or less, that the file is small, and that it contains no personal data: no names, paths, server addresses or real tasks. The `.cast` file is plain text, so you can search it too.
7. Update the "What you say, what you get" block in README.md so the quote and the receipt match the new recording.
8. Close the sandbox shell.

Next: [docs/README.md](docs/README.md) · [config.example.toml](config.example.toml)
