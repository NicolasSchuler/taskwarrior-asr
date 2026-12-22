# Architecture migration plan (completed)

This is the plan the first architecture migration followed, kept as a record for contributors. Its sixteen sections are done. The [architecture guide](../architecture.md) describes the code as it is now, and the [user guides](../README.md) describe behavior; where this plan and those pages differ, they are right.

## Migration strategy

Keep one Rust crate. First reproduce each reported defect with a focused test, then correct it in the smallest useful change. Move working code behind its new owner separately where practical. Maintain a working build between steps. Change public behavior deliberately and document it in the corresponding guide.

The critical sequence runs from project scope and task identity through validated operations, mutation results, history, recovery, and meeting coordination. Credential, terminal, audio, and reporting work can proceed independently once isolated tests are available. Fix immediate risks in place before moving large modules.

| Milestone | Work in order | Completion criterion |
| --- | --- | --- |
| Protect users and establish a baseline | 1–5 | No unintended scope expansion, unlisted model target, credential reuse across providers, invisible selection, or late confirmation after cancellation |
| Define operations and ownership | 6–8 | Every caller uses the same validated plan and receives the actual effects of execution |
| Coordinate persistent state | 9–12 | Undo preserves independent changes, retry cannot silently replay uncertain writes, and meetings and recordings are recoverable as reported |
| Simplify the interfaces | 13–15 | Providers, presentation, transport, and local storage have explicit responsibilities |
| Verify the migration | 16 | Compatibility, failure, platform, documentation, and performance checks are accounted for |

## Protect users and establish a baseline

### 1. Regression infrastructure and compatibility

Build on the isolated environment in `tests/integration.rs`. Extract shared helpers under `tests/support/` for temporary Git repositories, native Taskwarrior exports, synthetic configuration, mock providers, subprocess failures, and deterministic process synchronization. Add pseudo-terminal support for resizing and signals. Split tests by workflow as the suite grows.

Preserve representative older editor drafts, retry audio, transcripts, items, metadata, history lines, meeting records, Markdown notes, and performance records. Cover CLI aliases, flags, exit codes, JSON shapes, MCP schemas and resources, configuration defaults, and environment precedence. Add optional fields with defaults. Keep existing serialized names and avoid bulk state migration.

**Verify** that tests clear inherited taskvoice settings, use disposable databases and mock services, and never open a real microphone. Keep existing tests accounted for when moving them. Assert durable state alongside returned receipts.

### 2. Project resolution and scope

Separate a resolved repository project, a query scope, and an assignment for a new item. Preserve the differences between an unusable repository name, a genuinely global workspace, an explicitly global item, and inheritance. Centralize precedence for explicit options, aliases, worktrees, subprojects, last-repository fallback, and saved origins. Resolve context independently of workspace queries and Markdown generation.

Require a concrete matching repository project for automatic mirrors. Reject invalid explicit MCP directories before access. Prevent unresolved contexts from silently authorizing all-project reads or existing-task mutations. Keep deliberate global operations available. Override Taskwarrior's native default when an item must be global. Treat `--all` as a query option and preserve global meeting and retry origins unless explicitly overridden.

**Verify** with a punctuation-only repository, another project's annotated task, native default projects, missing directories, explicit overrides, subprojects, worktrees, global operations, saved captures, and meetings reprocessed from a different directory. Compare actual exports and Markdown with reported scope.

### 3. Model targets and stable identities

Build each model prompt and its permitted ID-to-UUID mapping from the same ranked selection. Use that selection for initial and repair validation, including the final prompt after reducing long meetings. Retain the full snapshot for local workflows. Resolve editor targets to UUIDs before confirmation and recheck relevant task preconditions before execution.

**Verify** that the first omitted task is rejected in both capture and meeting prompts, including repaired replies. Renumber, remove, or change the selected task between Review and execution and check that another task cannot be modified.

### 4. Credentials and safe diagnostics

Compare provider origins by scheme, host, and effective port in `init`. Require deliberate credential selection after an origin change. Clarify blank input, removal, and same-endpoint inheritance for inline and environment-backed keys. Respect explicit runtime overrides. Keep configuration errors limited to safe field, location, and diagnostic information. Avoid raw provider bodies, model fields, credentials, and transcripts in errors, notifications, and worker logs.

**Verify** authorization headers on local mock endpoints and use synthetic sensitive values in malformed configuration, transcription, and model responses. Check terminal, JSON, and durable diagnostic paths.

### 5. Terminal visibility, cancellation, and process ownership

Measure wrapped physical rows once for Today, Triage, and Review. Account for Unicode display width, styling, footers, expanded previews, changes of selection, and resize. Keep the action target visible or disable the action. Give each interactive operation a single interruptible input owner, including recording, plain confirmation, retry, ambiguous selection, meeting deletion, and overlay exit. Check cancellation before mutation and preserve results if a signal arrives after execution starts.

Coordinate hotkey worker startup, lock and PID publication, timeout, cancellation, and reaping. Retain stale-PID safeguards.

**Verify** real terminal frames using long descriptions and a small pseudo-terminal. Exercise a signal followed by Enter, automatic recording termination, and a delayed worker. Check both the displayed selection and the resulting database state.

## Define operations and ownership

### 6. Domain types and validated operations

Keep `StructuredItem` as the compatible input format for models, editor drafts, and saved items. Convert it into operation-specific data for creating tasks, recording findings, completing with an optional note, annotating, updating, starting, and stopping. Keep restricted direct actions such as deletion outside model input. Represent unchanged, cleared, and assigned patch fields explicitly.

Resolve identifiers, projects, dates, tags, capture origin, and annotation policy before execution. Rebuild the plan after an edit, skip, or assignment change. Use it for plain Review, terminal Review, command preview, and execution. Preserve mixed-project transcript suppression and the inbox policy.

**Verify** all items before the first write. Compare previews and exports for invalid project names, mixed batches, and edited targets. Completing without a note through Today, Triage, CLI, or MCP must not add an annotation.

### 7. Taskwarrior adapter

Separate executable discovery, deadlines and subprocess execution, argument construction, export parsing, native receipts, queries, and typed errors under `taskwarrior`. Keep noninteractive execution, context handling, identifier checks, and batched ID lookup. Move application policy, history, and recovery to their own owners. Restrict raw writes after callers migrate.

**Verify** command arguments and export fixtures independently of the UI. Compare subprocess counts for batch creation before and after the extraction.

### 8. Recorded mutations and explicit results

Migrate direct commands, Today and Triage, MCP, interactive captures, hotkey, retry, and meetings to one service for executing validated operations and recording effects. Distinguish applied, rejected, and unknown mutations. Track optional annotations, identifier availability, history persistence, remaining work, and output delivery independently. Derive receipts, undo availability, retry decisions, and notifications from these facts.

**Verify** an annotation-only failure creates no successful history record. A failed optional annotation must preserve the successful primary effect. An unavailable UUID or failed journal write must not encourage replay or advertise an unavailable undo.

## Coordinate persistent state

### 9. Conflict-aware undo and history

Separate journal storage, recorded effects, inverse operations, and undo coordination. Record the UUID, affected fields and tag changes, prior values, expected resulting values, and additional effects. Revert only effects still safe to reverse. Preserve independent edits and report conflicts. Order the prior-state read, mutation, and history append across taskvoice processes. Keep user input and model inference outside the mutation lock.

Give undo its own result for each reversal. Retain failed substeps, including annotation removal, and preserve reverse ordering for repeated changes to one task. Make dry-run explain conflicts. Read historical entries without rewriting the journal and document the conservative behavior when an old record lacks enough information for safe reversal.

**Verify** native edits, competing writers, identical and conflicting field edits, partial reversals, repeated undo, missing UUIDs, older records, and corrupt trailing history lines.

### 10. Durable recovery and retry

Move failed storage, sidecars, in-flight ownership, retry selection, replacement, and reconciliation out of `toggle`. Reuse the existing capture and journal information. Mark consumed work durably before receipts, notifications, synchronization, or overlays. Make output fallible. Ensure generic error handling and destructor cleanup cannot requeue successful writes.

| Last known state | Recovery decision |
| --- | --- |
| Failed before mutation | Preserve recoverable input |
| Canceled before mutation | Respect the workflow's discard or keep decision |
| Confirmed partial commit | Preserve only definitely outstanding operations |
| Confirmed full commit | Exclude it from retry even if cleanup fails |
| Write outcome unknown | Retain evidence and require reconciliation before replay |
| Process died | Recover according to durable progress and ownership |

**Verify** a broken output pipe, failed unlink, kill before and after a write, timeout after an actual write, partial retry, failed replacement, and a saved question receiving an empty answer. Do not promise atomicity across the external executable and the local filesystem.

### 11. Meeting lifecycle and artifact ownership

Separate session storage, recording, transcription, model analysis, notes, queries, and workflow coordination. Track audio availability, transcription, analysis, notes, task commits, and pending retry separately while retaining old status names.

Coordinate reprocessing, retry, updates, and deletion per session. Reload state before mutation and prevent stale saves. Include successful commits without known UUIDs in duplicate prevention. Specify consistent ordering for retry, session, and history locks. Revalidate meeting identity, symlink safety, and applicable repository containment before implicit replacement or deletion. Preserve deliberate explicit output choices.

Represent analysis failure as an outcome. Preserve good summaries on later outages, propagate workspace warnings, and never turn a fallback explanation into a finding.

**Verify** concurrent reprocessing, explicit recommit, retry versus deletion, missing identifiers, reused note paths, global meeting assignment, and an outage followed by successful analysis.

### 12. Audio backpressure and recovery

Bound outstanding samples across the active buffer, queue, and spooler while keeping callbacks nonblocking. Stop in a controlled manner if buffering cannot continue safely. Distinguish recoverable transcription failures from missing, unwritten, or unencodable audio. Preserve metadata when cleanup fails so leftover chunks cannot be duplicated.

**Verify** stalled storage, slow transcription, encoding failure, full disk, failed unlink, and ordinary chunk boundaries with synthetic audio. Check memory bounds and truthful recovery messages.

## Simplify the interfaces

### 13. Providers and shared HTTP

Move HTTP construction and transport errors into `http` and remove terminal dependencies there. Separate LLM requests, prompt construction, permitted target selection, validation, meeting interactions, and question handling. Keep fallback decisions with workflows. Move local tokenization and search utilities outside model code.

**Verify** empty and reasoning-only answers, malformed responses, repair, deadlines, retries, usage accounting, and long-meeting reduction. Local search must work independently of model clients.

### 14. CLI, MCP, diagnostics, and reporting

Move common flag parsing out of command execution. Separate screen event loops from handlers. Check conversions and date arithmetic before execution. Preserve output streams, exit codes, and noninteractive safeguards.

Use typed MCP arguments matching the published tool definitions, reject unknown fields, and separate JSON-RPC transport from operations. Keep field clearing, defaults, structured results, and errors consistent. Give Doctor a typed report with its own status and failure count. Select performance records once before deriving statistics, charts, and JSON. Define zero limits and combined filters explicitly.

**Verify** every tool's valid and invalid arguments, misspellings, Doctor status independent of formatting, empty selections, combined filters, and numeric overflow without panics.

### 15. Application composition and dependency direction

Reduce `lib.rs` to composition, dispatch, and a deliberate public surface. Move capture, review, retry, questions, workspace collection, queries, and mutations to application workflows. Replace long parameter lists with focused requests and results. Avoid passing one all-purpose dependency container through every workflow.

Extract private directories, atomic writes, file locking, append operations, permission preservation, and durability handling from configuration and individual stores. Set intended permissions before replacement. Keep each file format with its owning subsystem. Inventory consumers in the binary, integration tests, and downstream Rust code before narrowing public modules. Preserve forwarding APIs where needed.

| Owner | Owns | Dependency rule |
| --- | --- | --- |
| Domain | Projects, task identity, patches, operations, outcomes | Independent of UI, storage, and providers |
| Application | Workflow decisions, planning, and orchestration | Calls adapters and returns typed results |
| Taskwarrior | Commands, native output, queries, errors | Independent of Review and recovery decisions |
| History and recovery | Journal, reversals, capture storage, eligibility | Independent of hotkey and presentation |
| Meetings | Session state and artifact ownership | UI consumes meeting results |
| Providers | Transport, prompts, validation | No Taskwarrior execution |
| CLI, terminal, MCP | Input, protocol, presentation | Share application operations |
| Local state | Filesystem and lock primitives | No domain file formats |

**Verify** permission modes, lock ordering, direct consumers, and the absence of reverse dependencies. Remove obsolete helpers and redundant lint suppressions after migration.

## Verify the migration

### 16. Compatibility, performance, documentation, and cleanup

Run shared behavioral cases through each interface that supports them. Compare creation, finding, completion, update, annotation, start and stop, assignment, history, and partial failure. Preserve intentional differences in inbox tags, finding annotations, and confirmation. Include injected provider, database, journal, storage, output, process, and terminal failures.

Measure CLI startup, queries, subprocess counts, batches, large workspace selection, slow spooler memory, accumulated history and retry cost, and test feedback time using small representative inputs first. Investigate regressions against equivalent workloads.

Update the relevant [user guide](../README.md) with each behavior change. Cover projects, capture, undo and retry, meetings, coding agents, configuration, privacy, scripting, and troubleshooting. Update setup guidance when authentication changes. Document the implemented architecture, state ownership, development conventions, and compatibility decisions for contributors at completion.

Use the [contribution checks](../../CONTRIBUTING.md) on changed targets and run the complete suite at integration points. Record which platform and provider checks were actually performed.

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
CI=1 cargo test --locked
cargo +1.89.0 check --locked --all-targets
cargo deny check
bash scripts/check-docs.sh
```

Verify supported Ubuntu and macOS builds. Report mocked coverage separately from live provider, microphone, desktop, and hotkey testing. Keep user data and unrelated working changes intact throughout the migration.

## Implementation and verification

The migration kept a single crate. The [architecture guide](../architecture.md) describes the resulting modules, lock ordering, and Rust compatibility changes. The following checks cover the work across all sixteen sections.

| Area | Implementation and evidence |
| --- | --- |
| Project, identity, credentials and terminal | Shared scope resolution, prompt selection and UUID checks protect the selected task. [Scope](../../tests/scope.rs), [credentials](../../tests/credentials.rs) and [terminal](../../tests/terminal.rs) tests exercise native defaults, provider changes, resizing and cancellation. |
| Planning, execution and undo | [Planning](../../src/planning.rs) produces typed operations. [Recorded mutations](../../src/history/record.rs) and [undo tests](../../tests/history.rs) cover partial effects, unavailable history, conflicting edits and concurrent writers. |
| Recovery, sessions and audio | [Recovery tests](../../tests/recovery.rs) interrupt actual writes and break receipt delivery. [Meeting tests](../../tests/meetings.rs) exercise concurrent sessions and provider failure. [Audio tests](../../src/audio.rs) account for outstanding samples under a stalled spooler. |
| Providers, workflows and interfaces | [Application workflows](../../src/application.rs) coordinate the adapters. [Interface tests](../../tests/interfaces.rs) check CLI behavior alongside module tests for provider replies, MCP arguments, Doctor reports and performance filters. |

At the end of the migration the whole suite passed on macOS with Taskwarrior 3.6.0 and on Ubuntu 26.04 with Taskwarrior 2.6.2. Both runs used ARM64, `CI=1`, isolated Taskwarrior databases and mock providers. Formatting, Clippy with warnings denied, all-target compilation on Rust 1.89.0, public and private Rust documentation, and offline dependency checks passed. The dependency check used the cached advisory database.

### Cost of the changes

These numbers describe the code at the end of this migration; later changes, such as writing a new task with its notes in one `task import`, changed several of them (see [Performance measurements](performance-and-test-plan.md)). The table gives median elapsed milliseconds and the number of native `task` subprocesses per command. The macOS comparison used debug builds, one warm-up and five alternating rounds per build. Each database started with 40 tasks and 100 saved transcripts. After warm-up, each journal was seeded with 1,000 copies of its own five-task entry with distinct batch IDs. A local model stub returned five fixed tasks. Notifications, repository detection, transcript annotations and metrics were off.

| Command | Baseline ms | Migrated ms | Baseline calls | Migrated calls |
| --- | ---: | ---: | ---: | ---: |
| `--version` | 7.3 | 7.6 | 0 | 0 |
| `today --json` | 35.7 | 36.3 | 2 | 2 |
| `retry --list --json` | 12.2 | 11.9 | 0 | 0 |
| Single `add --json` | 45.0 | 47.3 | 2 | 2 |
| Five tasks via `text --yes --json` | 160.5 | 164.8 | 10 | 10 |
| Five-task `undo --dry-run --json` | 13.9 | 32.3 | 0 | 1 |

Preview now reads all affected tasks in one export to report conflicts. Actual undo rechecks each target before changing it. Saving the expected state increased the synthetic journal from 939,000 to 2,209,000 bytes. Older entries without enough evidence for a safe reversal are skipped. These measurements describe this workload only.

### Remaining limits

Native Taskwarrior processes outside taskvoice can still change a task between validation and execution. An interrupted write with an unknown outcome requires [manual reconciliation](../undo-and-retry.md#if-a-write-might-have-succeeded). The audio budget covers outstanding raw samples. Total process memory, physical disk exhaustion, real microphones, desktop notifications, system hotkeys, live providers and external Rust consumers remain unverified.

Next: [Contributing](../../CONTRIBUTING.md) · [Architecture](../architecture.md) · [Performance measurements](performance-and-test-plan.md)
