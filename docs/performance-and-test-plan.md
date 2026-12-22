# Performance and test implementation plan

Contributors can use this plan to reduce the time spent waiting for Taskwarrior and the test suite while protecting the results of captures, Review, and undo.

The starting checkout had 390 passing tests on macOS with Taskwarrior 3.6.0. Distinct executable source lines outside test code were 80.9% covered. Coverage identifies paths to exercise. The checks below also verify native task state, persisted files, and what users see.

## Implementation order

1. **Recent findings and digest.** In [native queries](../src/taskwarrior/queries.rs), send the early cutoff as Unix seconds. Keep the one-day margin, the exact Rust comparison using completion time with entry time as fallback, and newest-first ordering. Handle dates outside the native filter's useful range conservatively. Compare against an unfiltered export for project, tag, subproject, sibling, cutoff, old date, and time zone cases. Measure release builds on small and larger disposable stores.
2. **Local test feedback.** Document Nextest as an optional local runner while retaining Cargo's CI and documentation test path. Isolate the [pseudo-terminal](../tests/terminal.rs) from inherited Kitty settings. Confirm identical test selection and measure the warm suite. The first run identified the 15-task Today fixture as the slowest test. Import the bulk of its setup together, keep real CLI additions for both ready and waiting tasks, and compare the isolated test before and after.
3. **Interactive workflows.** Exercise the real Review and editor through a pseudo-terminal using saved items and a disposable editor. Test navigation, skip, invalid edits, cancellation, confirmation, and the resulting queue, history, and tasks. Test triage scope, stale ordering, active and waiting exclusions, actions, summary, and undo.
4. **Capture and recovery.** Use synthetic audio, mock servers, and controlled worker termination to cover hotkey startup and shutdown, live meeting spooling failures, cancellation during transcription, and recoverable pending audio. Simulate uncertain follow-up annotations and failed reads after acknowledged writes. Verify the journal, warnings, and absence of duplicate retry work.
5. **Workspace reads.** Request recent findings only for interactive Review. Keep open tasks for identity checks and keep the model's project and tag context. Check plain, automatic, hotkey, retry, and meeting paths with counted subprocesses. Preserve warnings for reads that still run.
6. **Performance records.** Separate question preparation from model latency, include retry and Markdown reads in task counts, and check the recorded stages using controlled requests. Skip receipt history for JSON and parse only the latest valid records needed for the badge. Bound rotation by both bytes and rows with space for subsequent appends. Verify malformed lines, disabled recording, legacy records, concurrent writers, and report selection.
7. **Status and task lists.** Keep cooldown stamps distinct across global scope and projects, including punctuation, case, and long common prefixes. Combine pending and waiting reads for status, today, and project summaries. Compare the combined result to separate native reads and check UUID deduplication, waiting counts, ordering, and project isolation.
8. **Batch validation.** Fetch multiple distinct UUIDs in one preflight export under the history lock. Validate every target before the first write, including repeated targets, numeric IDs, closed tasks, missing rows, and scope. Preserve the fresh checks for later writes and real undo. Check subprocess counts, failed exports, partial commits, and external edits.
9. **Review and list CPU costs.** Tokenize each candidate once for related hints. Preserve scoring, tie order, recent finding limits, and display sanitization. Compute task ages and overdue sort keys once per list using one clock reading. Compare selected tasks and ordering with the earlier behavior.

## Verification

Use the [isolated harness](../tests/support/mod.rs) with a disposable Git repository, config, Taskwarrior database, and state. Keep model traffic on loopback and use no real microphone, external editor configuration, or desktop notifications. Use deterministic output assertions and process counts in tests. Keep elapsed time comparisons outside pass criteria.

Run focused tests during each change, then formatting, Clippy, the complete locked suite with Taskwarrior required, and line coverage. Verify the supported Rust version and both native Taskwarrior generations where available. Report platform gaps separately. For speed comparisons, alternate the baseline and changed release binaries on the same fixtures, warm both first, and compare outputs before interpreting medians. Keep component measurements separate from end-to-end timings.

## Measured results

The largest savings came from removing date parsing during native queries and skipping the findings query when Review cards are hidden. The Markdown mirror still reads findings when configured. On a five-task update, the initial target check now uses one export instead of five. Each later write still fetches the latest task state.

These are median command times in milliseconds for seven paired runs on Apple Silicon with Taskwarrior 3.6.0. Each pair alternated the original checkout and the changed release build after a warm-up. The smaller store held 240 open tasks, 60 older completions and 28 findings. The larger one held 1,200 open tasks, 3,000 older completions and the same 28 findings. Both included subprojects and siblings.

| Command | 328 tasks before | After | 4,228 tasks before | After |
| --- | ---: | ---: | ---: | ---: |
| `digest --since 365` | 139 | 47 | 1,297 | 100 |
| `context --format json` | 125 | 44 | 1,400 | 101 |
| `text --yes` with a local mock | 226 | 119 | 1,227 | 176 |
| `retry --yes` with five UUID updates | 389 | 246 | 1,579 | 480 |
| `today` | 42 | 32 | 98 | 67 |
| `status` | 46 | 35 | 94 | 67 |
| `triage` | 38 | 38 | 69 | 62 |

All commands used JSON output and disabled notifications. Read results matched after excluding the generation timestamp. Each write used a fresh copy of the same store. Checks compared the affected items, undo availability and updated priorities. The capture fixture had no Markdown mirror and used a loopback model returning one task. Real model latency, hooks, storage and sync settings will change total times. Triage showed no measurable benefit in the smaller store.

The new digest also matched the ordered task and finding UUIDs from a full export for 30 combinations of time zone and lookback. The five zones included UTC, Berlin, Los Angeles, Kathmandu and Kiritimati. The six lookbacks ranged from one to 30,000 days.

Two component measurements help explain the changes to Review and receipt rendering. After checking that the hints matched, timing ten proposals against 1,000 open tasks gave medians of 42.7 ms before and 3.2 ms after across 11 paired samples. Preparing the badge from a log with 5,000 records took 6.8 ms before and 0.4 ms after across 17 paired samples. For 20 records both paths took about 0.02 ms. JSON receipts skip this work.

### Connections and uploads to the servers

Opening the server connections while the user speaks saved the simulated handshake time in full. A loopback language model was put behind a proxy on the machine's network address that delayed each new connection by 250 ms, standing in for DNS, TCP and TLS setup to a remote server, and the speech-to-text mock answered after 800 ms. Over nine alternating pairs of `--file` captures with release builds, the median fell from 1,158 ms to 911 ms. Each run opened one connection to the proxy; with the warm-up it was opened by `GET /v1/models` without an `Authorization` header during the transcription. The measurement covers `--file`, where only the language model is warmed up, because recordings need a microphone; local servers are not warmed up at all.

Converting `--file` WAV input to 16 kHz mono cut the upload of a one-minute 48 kHz stereo file from 11.5 MB to 1.9 MB, the size of the same minute recorded at 16 kHz. On loopback the two inputs took a median of 211 ms and 217 ms end to end over nine alternating runs, so the conversion costs less than the run-to-run spread; on a real network the 9.6 MB smaller upload saves several seconds.

### TLS provider

HTTPS goes through `reqwest` with `rustls` and its default cryptography, `aws-lc-rs`. A December 2026 comparison with `ring` on Apple Silicon (Rust 1.100, two build jobs, without `sccache`, alternating builds) measured a stripped release binary of 8.9 MB with `aws-lc-rs` and 7.5 MB with `ring`, 1.4 MB or 16 % smaller. Whole clean builds varied from 114 to 336 seconds with machine load, so they gave no usable comparison; per crate, `aws-lc-sys` took 35 to 39 seconds against 5 to 11 seconds for `ring`, about 30 seconds per clean build. Both are inside the licences allowed by [deny.toml](../deny.toml) and need at most Rust 1.71, both work on macOS and Linux, and both compile C, so neither makes the build C-free.

taskvoice keeps `aws-lc-rs`. With it, `rustls` offers the post-quantum key exchange X25519MLKEM768 by default, while `rustls` 0.23 marks its `ring` provider as deprecated for lacking post-quantum support. Switching would also need the provider installed by hand before the first client, because `reqwest` without a built-in provider panics otherwise. 1.4 MB and half a minute per clean build do not outweigh that.

### MCP calls

The MCP server used to run `git rev-parse` twice for every call. It now keeps each folder's Git details and checks with a few file reads that the repository, branch and commit are unchanged. A repeated call in the same repository runs no `git` at all. The table shows median milliseconds for five paired sessions of release builds over stdio, alternating the two builds, five calls each. The large store held 1,250 open tasks, 300 findings and 2,000 older completions in 30 projects; the small one held 62 open tasks, 14 findings and 100 completions. The machine was heavily loaded (load average about 30 on 10 cores), so the absolute times are high. `list_meetings` reads no tasks, so it shows the Git cost alone.

| Call | Large before | After | Small before | After |
| --- | ---: | ---: | ---: | ---: |
| `list_todos` with `limit: 10` | 56.1 | 27.5 | 17.9 | 8.7 |
| `search_findings` with a query | 49.9 | 30.1 | 17.5 | 8.3 |
| `get_project_context` | 67.2 | 54.1 | 28.9 | 18.5 |
| `list_meetings` | 10.8 | 0.2 | 10.0 | 0.1 |
| Four `list_todos` sent together, last reply | 140.6 | 119.6 | 68.9 | 33.7 |

Calls still run one after another. Running reads side by side would save at most one call's time when a client sends several reads at once: four `task export` processes in parallel took 179 ms against 247 ms one after another on the same loaded machine. It would also reorder replies and need a write barrier, so the server keeps its strict order. Every reply was checked in both builds, including a read sent right after a write.

### Today and Triage keys

A change in Today used to read the task, write it, read it back and then read the whole list again. The list read now also returns the changed task, so a change takes three `task` calls instead of four. The first read stays: it still notices a task changed elsewhere before overwriting it. Triage also takes three. The unit tests count these calls for every action. The screens now draw only after a key, a resize or when the minute changes, and they rewrite only the rows that changed.

The table shows medians for release builds of 0.1.1 and the change, alternated in pairs on a 120 × 50 pseudo-terminal in December 2026. The small store held 40 open tasks in the project. The large one held 391 open tasks in the project among 5,050 tasks. `s` was measured alternating with `j` over five pairs on the small store and four on the large one. `j` alone was measured over three pairs. "Settle" is the time from the key press until the screen's last byte.

| Measurement | Small before | After | Large before | After |
| --- | ---: | ---: | ---: | ---: |
| `s` (start or stop), settle in ms | 112 | 86 | 284 | 230 |
| `task` calls per `s` | 4 | 3 | 4 | 3 |
| `j` (move down), bytes written | 4,063 | 270 | 5,478 | 304 |
| `j`, settle in ms | 0.6 | 0.6 | 0.7 | 0.8 |
| CPU over 5 s without input, in ms | 40 | 0 | 50 | 0 |

Neither build wrote anything while idle, but 0.1.1 rebuilt the frame every 50 ms to find that out. On the large store, the list read that also returns the changed task took 60 ms against 59 ms for the list alone, and saved a separate 48 ms read. An action whose status line pushes the list down by a row still rewrites the rows below it.

### Writes, Git and the shell hook

A new task or finding is now written with its notes in one `task import`, a command runs `git` once and reads the commit only for a finding, the terminal size comes from the terminal driver instead of `tput`, a repeated `status --cooldown` in the same folder starts no process, and `last_repo` and similar rebuildable files skip the full disk flush. The table shows median milliseconds of two release builds, alternating in every pair, with exact process counts from logging stand-ins. The earlier build is the December 2026 improvement branch before these changes; the later one also contains that branch's newer screen and `ask` changes, which do not change the processes or files these commands use. The commands ran without a terminal, as from a hotkey daemon or an agent, in an isolated sandbox on an Apple M4 (10 cores) with Taskwarrior 3.6.0 and a loopback model returning one task and one finding. The small store held the sandbox's 4 open tasks (10 pairs). The large one added 5,000 tasks: 3,333 pending and 1,667 completed, 556 of them findings, in two projects (8 pairs). The load average stayed between 9 and 23, so single runs varied widely; on the large store `text --yes` took 342 ms against 119 ms at best.

| Command | Small before | After | Large before | After | `task` runs | `git` runs | `tput` runs |
| --- | ---: | ---: | ---: | ---: | :---: | :---: | :---: |
| `add` | 69.6 | 43.2 | 67.1 | 63.6 | 2 → 2 | 2 → 1 | 2 → 0 |
| `note` | 54.8 | 36.2 | 233.0 | 96.2 | 3 → 2 | 2 → 2 | 2 → 0 |
| `text --yes`, one task and one finding | 106.8 | 50.5 | 963.2 | 444.6 | 9 → 6 | 2 → 2 | 2 → 0 |
| `status --oneline` | 24.0 | 17.4 | 49.8 | 43.0 | 1 → 1 | 2 → 1 | 2 → 0 |
| `status --oneline --cooldown 60m`, repeated | 16.2 | 4.8 | 23.4 | 6.7 | 0 → 0 | 2 → 0 | 2 → 0 |
| `context` | 32.4 | 17.9 | 89.9 | 51.8 | 2 → 2 | 2 → 1 | 2 → 0 |

The large-store gains come mostly from the notes: in Taskwarrior 3 a change by UUID, which `annotate` is, costs far more than an import. `add` writes no note, so on the large store it gains only the `git` and `tput` runs. Waiting for `task` without 1 ms polls was not measured on its own.

A cache of the open tasks for `status --oneline`, keyed by the Taskwarrior files' size and time, was considered and left out. With `--cooldown`, as the shell hook runs it, a repeat in the same folder now takes about 5 to 7 ms and starts no process, and the first call in a window costs one `task` run (about 43 ms on the large store). The cache would only save that first call, and would have to follow Taskwarrior 3's write-ahead log and Taskwarrior 2's separate files to stay correct.

## Test feedback

The Today listing test now seeds 14 tasks in one native import and uses the CLI to add one ready and one waiting task. The isolated test took a median of 2.89 seconds before and 0.56 seconds after across five paired runs with warm binaries.

All 408 tests passed with Taskwarrior required on macOS with Taskwarrior 3.6.0 and in a Debian container with Taskwarrior 2.6.2. Rust 1.89 also passed `cargo check --locked --all-targets` in the container.

On the same warm macOS build, `CI=1 cargo test --locked --offline` took 22.3 seconds and `CI=1 cargo nextest run --locked --offline` took 12.9 seconds. Both ran all 408 tests. These are individual wall-clock observations. Cargo also checked for documentation tests, of which there were none.

Line coverage rose from **80.9% to 83.1%**. The comparison counts distinct source lines in the macOS `cargo llvm-cov` LCOV export under `src/`, excluding `tests.rs` files and inline test code. A line counts as covered if any run in the suite executed it. The raw HTML report includes test code, so its headline percentage differs.

| Area | Before | After |
| --- | ---: | ---: |
| All production lines | 15,325 / 18,949 | 15,857 / 19,082 |
| Review | 47.8% | 73.1% |
| Editor | 66.4% | 90.0% |
| Hotkey worker | 61.3% | 76.4% |
| Live meeting pipeline | 49.0% | 58.2% |
| Recording mutations for undo | 92.4% | 97.7% |

These tests use synthetic audio, child processes, loopback servers and pseudo-terminals. Live microphones, actual provider latency, desktop notification delivery and Kitty-specific interaction still need separate testing on the target system.

Next: [Contributing](../CONTRIBUTING.md) · [Architecture](architecture.md)
