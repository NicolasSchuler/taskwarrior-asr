# Taskvoice architecture

Contributors can use this guide to trace a command from input through Taskwarrior and find the code responsible for each decision, durable file and recovery path.

## From input to a task

1. [The binary](../src/main.rs) parses validated CLI arguments and maps the result to an exit code. [Library dispatch](../src/lib.rs) loads configuration, detects terminal capabilities, installs the signal watcher when needed and selects a workflow.
2. [Context resolution](../src/context.rs) chooses the project and repository settings. The query scope distinguishes an unresolved repository from an intentional all-project read. [Workspace collection](../src/application/workspace.rs) fetches open tasks, findings, projects and tags. [Project briefs](../src/context/brief.rs) own the Markdown mirror and require a matching concrete repository project.
3. [Capture](../src/application/capture.rs) combines recording or file input, transcription, structuring and Review. Typed text starts at structuring. [Questions](../src/application/questions.rs) use a separate read-only path. The hotkey [worker](../src/toggle.rs) commits without interactive Review. [Meetings](../src/meeting.rs) save a session and summary before offering task changes.
4. [Prompt construction](../src/llm/prompt.rs) selects the tasks the model can address. [Response validation](../src/llm/validation.rs) uses that selection on the initial attempt and repair. [Review](../src/application/review.rs) and [the editor](../src/application/editor.rs) may use the wider local snapshot. They bind selected task IDs to UUIDs before confirmation.
5. [Planning](../src/planning.rs) translates the compatible `StructuredItem` input into [domain operations](../src/domain.rs). An omitted assignment inherits the default, an empty project requests a global creation, and an empty patch field requests a supported clear. The planner applies annotation policy to the selected batch. The [argument builder](../src/taskwarrior/arguments.rs) translates the same operations for preview and execution.
6. [Recorded mutations](../src/history/record.rs) validate all targets before the first write, recheck later targets as the batch progresses and record actual effects. The [native adapter](../src/taskwarrior.rs) owns subprocess deadlines, exports, arguments and Taskwarrior results. [Capture commit](../src/capture_commit.rs) separates confirmed changes, failed work and uncertain writes. [Finalization](../src/application/commit.rs) resolves saved inputs before presenting a receipt.

Direct additions, completions, screen actions and MCP writes use the same recorded mutation methods. The entry points are `commit_batch_scoped` for batches and `apply_recorded_change_scoped` for direct changes such as snooze and delete. Use the unscoped methods only when the caller intentionally has no project restriction. Keep deletion out of parsed model input. See [direct commands](../src/commands/direct.rs), [screen actions](../src/commands/views.rs) and [MCP operations](../src/mcp.rs).

## Persistent state and failure handling

| Owner | Files and responsibilities |
| --- | --- |
| [State primitives](../src/state.rs) | Private directories, lock files, permission handling, append and atomic replacement. The owning subsystem chooses the file format. |
| [Journal](../src/history/journal.rs) and [undo](../src/history/undo.rs) | `history.jsonl`, expected values, inverse steps and partial reversals. Dry runs simulate reversals in reverse order. Actual undo checks the latest native row before acting. |
| [In-flight recordings](../src/in_flight.rs) | `processing/<id>/`, owner lock, audio, transcript and the marker that a write may have begun. |
| [Recovery](../src/recovery.rs) and [saved inputs](../src/recovery/store.rs) | `failed/`, metadata and claim transitions. A claimed input leaves the queue before any external write. A timeout preserves evidence separately from unattempted operations. |
| [Sessions](../src/meeting/session.rs) and [notes](../src/meeting/notes.rs) | Session JSON, chunk metadata, pending task work and ownership of exported Markdown. Reprocessing uses the saved origin. |
| [Hotkey](../src/toggle.rs) and [worker log](../src/worker_log.rs) | Worker launch, PID publication, stop, startup timeout and private diagnostics. |
| [Performance](../src/perf.rs) | Timing records, filtering and aggregation. [Presentation](../src/perf/presentation.rs) formats the selected data. |

On Unix, a retry takes the queue lock before a meeting lock, if any. A meeting takes its own lock before writing its note or entering the history lock. Note publication releases its lock before committing tasks. The history lock covers target checks, native writes and the journal update. Keep model requests and user confirmation outside that lock. An independent native Taskwarrior process can still change a task between a check and a write.

A successful primary change, a follow-up annotation, undo availability and delivery of a receipt can have different outcomes. Use `receipt_json()` for callers and reserve full serialization of inverse steps for the journal. A lost receipt cannot determine whether a task was written. Consult [recovery guidance](undo-and-retry.md#if-a-write-might-have-succeeded) before attempting a replay.

## Where to extend the interfaces

- Add flags and range checks in [the CLI](../src/cli.rs). Keep event handling in [terminal workflows](../src/commands/views.rs). [Layout](../src/ui/layout.rs) measures visible rows and the renderer reports whether the selected action is available.
- Change an MCP tool's schema and typed decoder together in [arguments](../src/mcp/arguments.rs). [Transport](../src/mcp/transport.rs) owns JSON-RPC. Keep stdout reserved for protocol messages.
- Put HTTP policy, deadlines and safe diagnostics in [shared transport](../src/http.rs). Provider-specific decoding belongs to [speech recognition](../src/asr.rs) or [chat completions](../src/llm.rs). Keep local ranking and text utilities in [text](../src/text.rs).
- Preserve serialized field names. Add defaults for older records. Re-exports in `taskwarrior`, `config`, `commands` and `toggle` keep older import paths usable. Some Rust sources need edits when constructing public structs directly. Examples include the new `CommittedItem.undo`, `UndoBatchReport.reversals` and `MeetingRecord.progress` fields. Doctor reports use `CheckStatus` in place of a string. The public `DoctorRow` renderer still accepts the original `label` field.
- Use the [isolated harness](../tests/support/mod.rs) and assert both the receipt and native state. Separate tests cover [history](../tests/history.rs), [recovery](../tests/recovery.rs), [terminal events](../tests/terminal.rs), [scope](../tests/scope.rs), [meetings](../tests/meetings.rs), [credentials](../tests/credentials.rs) and [interface contracts](../tests/interfaces.rs).

Next: [Contributing](../CONTRIBUTING.md) · [Architecture plan](architecture-plan.md) · [Performance and test plan](performance-and-test-plan.md) · [Undo and retry](undo-and-retry.md)
