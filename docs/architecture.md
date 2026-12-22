# Taskvoice architecture

Contributors can use this guide to trace a command from input through Taskwarrior, see allowed module dependencies, and know which seams are meant to extend versus stay concrete.

## Module map and dependency direction

Taskvoice is a single Rust crate. Dependencies point downward only: lower layers never import workflows, CLI, or UI.

| Layer | Modules | Allowed dependencies |
| --- | --- | --- |
| Foundation | [domain](../src/domain.rs), [state](../src/state.rs), [http](../src/http.rs), [process](../src/process.rs) | Standard library and external crates only; no internal crate imports. |
| Core rules & config | [config](../src/config.rs), [planning](../src/planning.rs), [text](../src/text.rs) | Foundation, plus [taskwarrior](../src/taskwarrior.rs) data/validation helpers for planning and ranking. |
| Adapters & stores | [taskwarrior](../src/taskwarrior.rs), [history](../src/history.rs), [recovery](../src/recovery.rs), [in_flight](../src/in_flight.rs), [capture_commit](../src/capture_commit.rs), [asr](../src/asr.rs), [llm](../src/llm.rs), [providers](../src/providers.rs) (builds both clients from the configuration and opens their connections while the user speaks), [audio](../src/audio.rs), [context](../src/context.rs), [perf](../src/perf.rs) (storage), [worker_log](../src/worker_log.rs), [notify](../src/notify.rs), [kitty](../src/kitty.rs) | Foundation and core rules; never import Review, CLI, or hotkey orchestration. Re-exports in `taskwarrior.rs` of `domain`, `history`, and `planning` exist strictly for backwards-compatible library paths. |
| Workflows & surfaces | [application](../src/application.rs), [meeting](../src/meeting.rs), [toggle](../src/toggle.rs), [commands](../src/commands.rs), [qa](../src/qa.rs), [mcp](../src/mcp.rs), [cli](../src/cli.rs), [ui](../src/ui/mod.rs), [perf/presentation](../src/perf/presentation.rs), [prompt](../src/prompt.rs), [doctor](../src/doctor.rs), [init](../src/init.rs), [settings](../src/settings.rs) (`taskvoice config`), [install](../src/install.rs) | Lower layers; share recorded mutations and context resolution rather than duplicating policy. |
| Composition root | [lib.rs](../src/lib.rs), [main.rs](../src/main.rs) | Wires config, terminal detection, signal handling, dispatch, and typed error hints. |

## From input to a task

1. [The binary](../src/main.rs) parses validated CLI arguments and maps typed errors to exit codes and hints. [Library dispatch](../src/lib.rs) loads configuration, detects terminal capabilities, installs the signal watcher when needed, and selects a workflow.
2. [Context resolution](../src/context.rs) chooses the project and repository settings, distinguishing an unresolved repository from an intentional all-project read. [Workspace collection](../src/application/workspace.rs) fetches open tasks, findings, projects, and tags. [Project briefs](../src/context/brief.rs) own the Markdown mirror and require a matching concrete repository project.
3. [Capture](../src/application/capture.rs) combines recording or file input, transcription, structuring, and Review. Typed text starts at structuring; [questions](../src/application/questions.rs) use a read-only path; the hotkey [worker](../src/toggle.rs) commits without Review; [meetings](../src/meeting.rs) persist a session and summary before offering task changes.
4. [Prompt construction](../src/llm/prompt.rs) selects the tasks the model can address; [response validation](../src/llm/validation.rs) enforces that selection on the initial attempt and repair. When the model still fails, [structuring](../src/llm/capture.rs) returns the raw words as one item together with the error, and each workflow decides: Review offers the item, while unattended captures (`--yes`, the hotkey) keep the words for `retry` as `capture_commit::ModelUnavailable` unless `--allow-fallback` is given. [Review](../src/application/review.rs) and [the editor](../src/application/editor.rs) bind selected task IDs to UUIDs before confirmation.
5. [Planning](../src/planning.rs) translates `StructuredItem` input into validated [domain operations](../src/domain.rs) and applies annotation policy. It is the one place that cleans free text bound for Taskwarrior (`clean_task_text`: line breaks and tabs become spaces, escape sequences and other control characters are removed). The [argument builder](../src/taskwarrior/arguments.rs) renders the same operations for preview and execution.
6. [Recorded mutations](../src/history/record.rs) validate all targets before the first write, recheck later targets as the batch progresses, and record actual effects. When `task` exits non-zero after saving (for example a failing `on-exit` hook), they read the task back and treat the write as applied (recorded, with a warning), rejected, or uncertain; undo does the same for its reversals. [Capture commit](../src/capture_commit.rs) separates confirmed changes, failed work, and uncertain writes, decides once what happens to the original capture after a failure, and builds the `--json` failure document; [finalization](../src/application/commit.rs) resolves saved inputs before printing a receipt, also for the part of a failed commit that was saved.

Direct additions, completions, screen actions, and MCP writes use the same recorded mutation entry points (`commit_batch_scoped` for batches, `apply_recorded_change_scoped` for direct changes like snooze and delete). Use unscoped methods only when no project restriction is intended. Keep deletion out of parsed model input (`ItemKind`).

## Axes of change

Add new variants along these seams without modifying core domain or history code:

- **CLI commands, flags, and interactive views:** Add flags and validation in [cli](../src/cli.rs), workflow handlers in [commands](../src/commands.rs) or [application](../src/application.rs), and single-pass row measurement in [layout](../src/ui/layout.rs) / [views](../src/ui/views.rs).
- **MCP tools and schemas:** Add or change a tool as one row of the [tool table](../src/mcp/tools.rs) (name, title, read or write hints, input and output schema, handler) with its typed decoder in [arguments](../src/mcp/arguments.rs); the row drives `tools/list`, dispatch and `--read-only`. Call scope (`cwd`, client folder, `--lock-project`) is decided in [scope](../src/mcp/scope.rs), and JSON-RPC framing and protocol versions stay isolated in [transport](../src/mcp/transport.rs). Text search for findings, tasks and `done` lives in [text::search](../src/text/search.rs).
- **OpenAI-compatible ASR and LLM behavior:** Keep HTTP client policy, deadlines, retries, and safe diagnostics in [http](../src/http.rs), and build the clients only through [providers](../src/providers.rs); extend provider decoding, prompts, or validation in [asr](../src/asr.rs) and [llm](../src/llm.rs), and local keyword ranking in [text](../src/text.rs). A local transcription program (`asr.command`) is the one alternative to the speech-to-text server and lives in [asr/command](../src/asr/command.rs), which runs it without a shell in its own process group and ends the group on timeout or cancellation; settings that run a command or change what is sent (`asr.command`, `[asr.extra_fields]`, `[llm.extra_body]`) come only from the user's config file.
- **Integration targets and audio sinks:** Add desktop/shell/agent snippets in [install](../src/install.rs), a coding agent `doctor` should recognize as one entry of its agent table there (name, configuration file, format), and new live-capture consumers behind `InputSink` in [audio capture](../src/audio/capture.rs). Only [audio/device](../src/audio/device.rs) talks to the microphone (`cpal`, default feature `microphone`); the WAV and DSP helpers in [audio/wav](../src/audio/wav.rs) are pure, and meeting chunking lives in [audio/chunks](../src/audio/chunks.rs).

## Non-extension points

Keep these concrete; do not wrap them in speculative traits or crates:

- **Single crate and concrete Taskwarrior adapter:** Do not split into a multi-crate workspace or introduce a generic `TaskStore` trait around [TaskwarriorClient](../src/taskwarrior.rs).
- **Direct HTTP client:** Keep [asr](../src/asr.rs) and [llm](../src/llm.rs) on shared `reqwest` via [http](../src/http.rs) rather than a multi-SDK provider abstraction hierarchy.
- **Subsystem-owned local files:** [state](../src/state.rs) provides private directories, atomic writes, and exclusive file locks (`File::lock`, which is `flock` on Linux and macOS, as in older versions, so old and new versions exclude each other during an upgrade); each owning module owns its own file format directly.
- **Unix only:** process and signal primitives (PID probes, the hotkey worker's stop signal, detaching from the terminal) live in [process](../src/process.rs), which refuses to compile for non-Unix targets instead of shipping stubs without these safeguards.
- **Closed domain operations:** Keep `Operation`, `ItemKind`, `CommittedKind`, `DirectChange`, and `PatchField` in [domain](../src/domain.rs) as closed enums, not trait objects.

## Core invariants

### Persistent state ownership and lock order

| Owner | Files and responsibilities |
| --- | --- |
| [state](../src/state.rs) | Private directories (`0700`), files (`0600`), atomic replacement, and exclusive `File::lock` guards; format-agnostic. |
| [journal](../src/history/journal.rs) and [undo](../src/history/undo.rs) | `history.jsonl`, expected values, inverse steps, and conflict-aware partial reversals. |
| [in_flight](../src/in_flight.rs) | `processing/<id>/`, owner lock, audio, transcript, and the write-started marker. |
| [recovery](../src/recovery.rs) and [store](../src/recovery/store.rs) | `failed/`, `.meta.json` sidecars, and `.committing` claim transitions before external writes. |
| [session](../src/meeting/session.rs) and [notes](../src/meeting/notes.rs) | `meeting_sessions/`, chunk metadata, pending task work, and exported Markdown ownership. |
| [toggle](../src/toggle.rs) and [worker_log](../src/worker_log.rs) | Hotkey worker launch, PID/lock coordination, startup timeout, and private diagnostics. |
| [perf](../src/perf.rs) and [presentation](../src/perf/presentation.rs) | `perf.jsonl` timing records, bounded rotation, filtering, and report formatting. |

Lock acquisition order is strictly `retry.lock` → meeting session lock (if any) → `history.lock`. Note publication releases its lock before committing tasks. Keep model requests and interactive Review outside `history.lock`. Use `receipt_json()` for caller receipts and reserve inverse-step serialization for the journal; consult [recovery guidance](undo-and-retry.md#if-a-write-might-have-succeeded) for uncertain writes.

### Sync/async, validation, and compatibility boundaries

- **Sync vs. async:** `tokio` async applies only to network providers ([http](../src/http.rs), [asr](../src/asr.rs), [llm](../src/llm.rs), [qa](../src/qa.rs), [doctor](../src/doctor.rs)), stdio MCP ([mcp](../src/mcp.rs)), signal watchers ([lib.rs](../src/lib.rs)), and async workflow orchestration ([application](../src/application.rs), [commands/queries](../src/commands/queries.rs), [meeting](../src/meeting.rs), [toggle](../src/toggle.rs)). Taskwarrior subprocesses, `state` locks, `domain`, `planning`, `audio` callbacks, and `ui` rendering stay synchronous.
- **Streams, safety, and unwinding:** Stdout carries results, JSON, and MCP protocol messages; stderr carries interactive UI and warnings. Pass untrusted text through `ui::sanitize_display_text`, confine `.taskvoice.toml` paths to the repository root, send its `instructions`/`vocabulary` to models only once approved (`context::trust`, filtered inside `resolve_context` so every caller gets the same answer), keep secrets/transcripts/raw provider bodies out of diagnostics and `perf.jsonl` (Taskwarrior and hook messages can quote task text; log `TaskwarriorError::log_summary` instead), and keep unwinding panics enabled (`TerminalGuard` and `LockGuard` rely on `Drop`).
- **Backwards compatibility and tests:** Preserve serialized field names and add `#[serde(default)]` for older records. Keep compatibility re-exports intact. Test changes through [tests/support/mod.rs](../tests/support/mod.rs) and assert both returned receipts and native Taskwarrior state.

Next: [Contributing](../CONTRIBUTING.md) · [Architecture plan](architecture-plan.md) · [Performance and test plan](performance-and-test-plan.md) · [Undo and retry](undo-and-retry.md)
