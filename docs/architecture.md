# Taskvoice architecture

Contributors can use this guide to trace a command from input through Taskwarrior, see allowed module dependencies, and know which seams are meant to extend versus stay concrete.

## Module map and dependency direction

Taskvoice is a single Rust crate. A module may use modules in its own layer or a lower one, never a higher one: lower layers never import workflows, CLI, or UI. [The layering test](../tests/layering.rs) enforces this table. It reads every `use` and path in `src/` outside test code, maps both ends to the most specific module named below, and fails on an upward dependency or a circle of modules that it does not list with a reason, on a listed exception that no longer exists, and on a module missing from the table, so a new module gets its place here in the same change. The remaining exceptions and their reasons are listed in that test.

| Layer | Modules | Allowed dependencies |
| --- | --- | --- |
| Foundation | [domain](../src/domain.rs), [state](../src/state.rs), [http](../src/http.rs), [tty](../src/tty.rs), [shutdown](../src/shutdown.rs) | Standard library, external crates and other foundation modules (`shutdown` reads `tty`'s hang-up state). |
| Core rules & config | [config](../src/config.rs), [planning](../src/planning.rs), [text](../src/text.rs) | Foundation and core. Exception: planning and text still use [taskwarrior](../src/taskwarrior.rs)'s `TwTask` and validation helpers. |
| Adapters & stores | [taskwarrior](../src/taskwarrior.rs), [history](../src/history.rs), [recovery](../src/recovery.rs), [in_flight](../src/in_flight.rs), [capture_commit](../src/capture_commit.rs), [asr](../src/asr.rs), [llm](../src/llm.rs), [audio](../src/audio.rs), [context](../src/context.rs), [perf](../src/perf.rs) (storage), [worker_log](../src/worker_log.rs), [notify](../src/notify.rs), [kitty](../src/kitty.rs) | Foundation, core rules and other adapters; never Review, CLI, or hotkey orchestration. Import task types from `domain`, recorded mutations and undo from `history`, and planning from `planning`; `taskwarrior` re-exports none of them. |
| Workflows & surfaces | [application](../src/application.rs), [meeting](../src/meeting.rs), [toggle](../src/toggle.rs), [commands](../src/commands.rs), [qa](../src/qa.rs), [mcp](../src/mcp.rs), [cli](../src/cli.rs), [ui](../src/ui/mod.rs), [perf/presentation](../src/perf/presentation.rs), [doctor](../src/doctor.rs), [init](../src/init.rs), [settings](../src/settings.rs) (`taskvoice config`), [install](../src/install.rs) | Lower layers and each other; share recorded mutations and context resolution rather than duplicating policy. |
| Composition root | [lib.rs](../src/lib.rs), [main.rs](../src/main.rs) | Wires config, terminal detection, the signal watcher from `shutdown`, dispatch, and typed error hints. |

## From input to a task

1. [The binary](../src/main.rs) parses validated CLI arguments and maps typed errors to exit codes and hints. [Library dispatch](../src/lib.rs) loads configuration, detects terminal capabilities, installs the signal watcher when the command's policy asks for it, and selects a workflow. Workflows never see the parsed command line: they get a `CaptureRequest` (config, state and working folders, `--project`/`--no-project`, `--instructions`, `--allow-fallback`), a `CaptureOutput` (an `OutputMode` for `--json`, `--plain`, `--yes`, `--overlay` and `--timings`, the terminal context, notifications) and their own clap arguments, so MCP or another caller can drive them without building a `Cli`. Whether the process should stop (a SIGTERM, SIGHUP or SIGINT, or a terminal that hung up) lives in [shutdown](../src/shutdown.rs), so every layer can check it without importing the composition root.
2. [Context resolution](../src/context.rs) chooses the project and repository settings, distinguishing an unresolved repository from an intentional all-project read. [Workspace collection](../src/application/workspace.rs) fetches open tasks, findings, projects, and tags. [Project briefs](../src/context/brief.rs) own the Markdown mirror and require a matching concrete repository project.
3. [Capture](../src/application/capture.rs) combines recording or file input, transcription, structuring, and Review. Typed text starts at structuring; [questions](../src/application/questions.rs) use a read-only path; the hotkey [worker](../src/toggle.rs) commits without Review; [meetings](../src/meeting.rs) persist a session and summary before offering task changes.
4. [Prompt construction](../src/llm/prompt.rs) selects the tasks the model can address; [response validation](../src/llm/validation.rs) enforces that selection on the initial attempt and repair. When the model still fails, [structuring](../src/llm/capture.rs) returns the raw words as one item together with the error, and each workflow decides: Review offers the item, while unattended captures (`--yes`, the hotkey) keep the words for `retry` as `capture_commit::ModelUnavailable` unless `--allow-fallback` is given. [Review](../src/application/review.rs) and [the editor](../src/application/editor.rs) bind selected task IDs to UUIDs before confirmation.
5. [Planning](../src/planning.rs) translates `StructuredItem` input into validated [domain operations](../src/domain.rs) and applies annotation policy. It is the one place that cleans free text bound for Taskwarrior (`clean_task_text`: line breaks and tabs become spaces, escape sequences and other control characters are removed). The [argument builder](../src/taskwarrior/arguments.rs) renders the same operations for preview and execution.
6. [Recorded mutations](../src/history/record.rs) validate all targets before the first write, recheck later targets as the batch progresses, and record actual effects. When `task` exits non-zero after saving (for example a failing `on-exit` hook), they read the task back and treat the write as applied (recorded, with a warning), rejected, or uncertain; undo does the same for its reversals. [Capture commit](../src/capture_commit.rs) separates confirmed changes, failed work, and uncertain writes, decides once what happens to the original capture after a failure, and builds the `--json` failure document; [finalization](../src/application/commit.rs) resolves saved inputs before printing a receipt, also for the part of a failed commit that was saved.

Direct additions, completions, screen actions, and MCP writes use the same recorded mutation entry points (`commit_batch_scoped` for batches, `apply_recorded_change_scoped` for direct changes like snooze and delete). Use unscoped methods only when no project restriction is intended. Keep deletion out of parsed model input (`ItemKind`).

## Axes of change

Add new variants along these seams without modifying core domain or history code:

- **CLI commands, flags, and interactive views:** Add flags and validation in [cli](../src/cli.rs), and give a new command its row in `Command::policy` there (runs before the config loads, signal handling, model pass, repository text, detached, config warnings): the match has no catch-all arm, so the compiler asks for it. Put workflow handlers in [commands](../src/commands.rs) or [application](../src/application.rs), and single-pass row measurement in [layout](../src/ui/layout.rs) / [views](../src/ui/views.rs). Read keys and prompt lines through [ui::input](../src/ui/input.rs), which sits on [tty](../src/tty.rs) (terminal reads that notice a hang-up); how a Kitty `--overlay` window closes is in [ui::overlay](../src/ui/overlay.rs).
- **MCP tools and schemas:** Add or change a tool as one row of the [tool table](../src/mcp/tools.rs) (name, title, read or write hints, input and output schema, handler) with its typed decoder in [arguments](../src/mcp/arguments.rs); the row drives `tools/list`, dispatch and `--read-only`. Call scope (`cwd`, client folder, `--lock-project`) is decided in [scope](../src/mcp/scope.rs), and JSON-RPC framing and protocol versions stay isolated in [transport](../src/mcp/transport.rs). Text search for findings, tasks and `done` lives in [text::search](../src/text/search.rs).
- **OpenAI-compatible ASR and LLM behavior:** Keep HTTP client policy, deadlines, retries, and safe diagnostics in [http](../src/http.rs); extend provider decoding, prompts, or validation in [asr](../src/asr.rs) and [llm](../src/llm.rs), and local keyword ranking in [text](../src/text.rs).
- **Integration targets and audio sinks:** Add desktop/shell/agent snippets in [install](../src/install.rs), a coding agent `doctor` should recognize as one entry of its agent table there (name, configuration file, format), and new live-capture consumers behind `InputSink` in [audio](../src/audio.rs).

## Non-extension points

Keep these concrete; do not wrap them in speculative traits or crates:

- **Single crate and concrete Taskwarrior adapter:** Do not split into a multi-crate workspace or introduce a generic `TaskStore` trait around [TaskwarriorClient](../src/taskwarrior.rs).
- **Direct HTTP client:** Keep [asr](../src/asr.rs) and [llm](../src/llm.rs) on shared `reqwest` via [http](../src/http.rs) rather than a multi-SDK provider abstraction hierarchy.
- **Subsystem-owned local files:** [state](../src/state.rs) provides private directories, atomic writes, and `flock` guards; each owning module owns its own file format directly.
- **Closed domain operations:** Keep `Operation`, `ItemKind`, `CommittedKind`, `DirectChange`, and `PatchField` in [domain](../src/domain.rs) as closed enums, not trait objects.

## Core invariants

### Persistent state ownership and lock order

| Owner | Files and responsibilities |
| --- | --- |
| [state](../src/state.rs) | Private directories (`0700`), files (`0600`), atomic replacement, and `flock` guards; format-agnostic. |
| [journal](../src/history/journal.rs) and [undo](../src/history/undo.rs) | `history.jsonl`, expected values, inverse steps, and conflict-aware partial reversals. |
| [in_flight](../src/in_flight.rs) | `processing/<id>/`, owner lock, audio, transcript, and the write-started marker. |
| [recovery](../src/recovery.rs) and [store](../src/recovery/store.rs) | `failed/`, `.meta.json` sidecars, and `.committing` claim transitions before external writes. |
| [session](../src/meeting/session.rs) and [notes](../src/meeting/notes.rs) | `meeting_sessions/`, chunk metadata, pending task work, and exported Markdown ownership. |
| [toggle](../src/toggle.rs) and [worker_log](../src/worker_log.rs) | Hotkey worker launch, PID/lock coordination, startup timeout, and private diagnostics. |
| [perf](../src/perf.rs) and [presentation](../src/perf/presentation.rs) | `perf.jsonl` timing records, bounded rotation, filtering, and report formatting. |

On Unix, lock acquisition order is strictly `retry.lock` → meeting session lock (if any) → `history.lock`. Note publication releases its lock before committing tasks. Keep model requests and interactive Review outside `history.lock`. Use `receipt_json()` for caller receipts and reserve inverse-step serialization for the journal; consult [recovery guidance](undo-and-retry.md#if-a-write-might-have-succeeded) for uncertain writes.

### Sync/async, validation, and compatibility boundaries

- **Sync vs. async:** `tokio` async applies only to network providers ([http](../src/http.rs), [asr](../src/asr.rs), [llm](../src/llm.rs), [qa](../src/qa.rs), [doctor](../src/doctor.rs)), stdio MCP ([mcp](../src/mcp.rs)), signal watchers ([shutdown](../src/shutdown.rs)), and async workflow orchestration ([application](../src/application.rs), [commands/queries](../src/commands/queries.rs), [meeting](../src/meeting.rs), [toggle](../src/toggle.rs)). Taskwarrior subprocesses, `state` locks, `domain`, `planning`, `audio` callbacks, and `ui` rendering stay synchronous.
- **Streams, safety, and unwinding:** Stdout carries results, JSON, and MCP protocol messages; stderr carries interactive UI and warnings. Pass untrusted text through `ui::sanitize_display_text`, confine `.taskvoice.toml` paths to the repository root, send its `instructions`/`vocabulary` to models only once approved (`context::trust`, filtered inside `resolve_context` so every caller gets the same answer), keep secrets/transcripts/raw provider bodies out of diagnostics and `perf.jsonl` (Taskwarrior and hook messages can quote task text; log `TaskwarriorError::log_summary` instead), and keep unwinding panics enabled (`TerminalGuard` and `LockGuard` rely on `Drop`).
- **Backwards compatibility and tests:** Preserve serialized field names and add `#[serde(default)]` for older records. The library target serves only the binary and the integration tests: every module is private, the public items are the re-exports in [lib.rs](../src/lib.rs) and its hidden `testing` module, and nothing is re-exported for compatibility. Test changes through [tests/support/mod.rs](../tests/support/mod.rs) and assert both returned receipts and native Taskwarrior state.

Next: [Contributing](../CONTRIBUTING.md) · [Architecture plan](architecture-plan.md) · [Performance and test plan](performance-and-test-plan.md) · [Undo and retry](undo-and-retry.md)
