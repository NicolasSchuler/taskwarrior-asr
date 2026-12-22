# Agent Guidelines for taskvoice

Single-crate Rust CLI and stdio MCP server (`taskvoice`, edition 2024, MSRV `1.89`). Read [docs/architecture.md](docs/architecture.md) for module boundaries, extension axes, and invariants, and [CONTRIBUTING.md](CONTRIBUTING.md) for sandbox and documentation rules.

## Verification Gate

Run `just check` before finishing any change. It enforces formatting, clippy (`-D warnings` + `Cargo.toml` lints, with and without the `microphone` feature), public and private rustdoc (`-D warnings`), tests with Taskwarrior required (`CI=1`), offline doc links (`lychee`), and unused-dependency detection (`cargo machete`).

Without `just`, run:

```bash
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo clippy --locked --all-targets --no-default-features -- -D warnings && RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked && RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --document-private-items && CI=1 cargo test --locked
```

Use `just deps` for dependency/advisory hygiene (`cargo deny`, `cargo machete`, `cargo outdated`), `just msrv` for Rust `1.89.0` compatibility, and `just cov` for line coverage.

- **Never touch real user data:** Tests must run inside [tests/support/mod.rs](tests/support/mod.rs) (`IsolatedEnv` with temporary Git/Taskwarrior/state dirs, cleared `TASKVOICE_*` vars, mocked ASR/LLM via `wiremock`, and no real microphone). Never run `taskvoice init` or `taskvoice install ... --apply` outside an isolated test; use `source demo/sandbox.sh` for manual checks.
- **Build artifact cleanup:** Run `just clean` after finishing work when build artifacts are no longer needed (global `sccache` keeps rebuilds fast), or `just cache-sweep` to trim stale Cargo artifacts during multi-step iteration.

## Interface-First Design Gate

Before editing code for any change touching multiple modules, public APIs, CLI/MCP contracts, or new capabilities, write a concise **max 15-line proposal** covering:

1. Affected modules and allowed dependency direction (checked against [docs/architecture.md](docs/architecture.md)).
2. Exact new or changed public signatures, types, CLI flags, or MCP schemas.
3. How a second variant or caller plugs in later without modifying core code.
4. Key behavioral tests (observable outputs, native Taskwarrior state, and failure modes).

## Architectural Triggers

- **Branching:** Extract a `trait` or closed `enum` on the 3rd `match`/`if-else` branch switching on a mode, backend, or strategy.
- **Boundary:** Keep core domain, planning, and text logic (`src/domain.rs`, `src/planning.rs`, `src/text.rs`) free of I/O, CLI, HTTP, filesystem, and Taskwarrior subprocess imports; depend on core types/interfaces wired at the composition root (`src/lib.rs` and workflow modules).
- **Data clumps:** Group 3+ recurring co-traveling parameters into a focused request/options struct instead of adding `#[allow(clippy::too_many_arguments)]`.
- **Visibility:** Default to private or `pub(crate)`. Every module is private and the library is not a stable API: only what `src/main.rs` and `tests/` need is public (the re-exports in `src/lib.rs` and its hidden `testing` module). Import items from their owning module; add no compatibility re-exports.
- **Anti-bloat:** Do not introduce speculative abstractions, traits, or workspace splits outside the axes of change declared in [docs/architecture.md](docs/architecture.md).

## Rust Data Types, Errors, and Ownership

- Use newtypes for domain IDs/units when mixing raw primitives is error-prone.
- Prefer closed `enum`s for bounded internal variants (`Operation`, `ItemKind`, `CommittedKind`, `DirectChange`, `PatchField`) and `trait`s only at true extension seams (e.g. `audio::InputSink`). Keep deletion out of `ItemKind`.
- Use structured `thiserror` error enums. `src/main.rs` selects user hints by error type/variant, never by matching taskvoice's own message strings.
- Keep ownership explicit: borrow (`&str`, `&[T]`) across boundaries and avoid reflexive `.clone()`. Keep unwinding panics (never `panic = "abort"`): `TerminalGuard` and `LockGuard` rely on `Drop`.
- Preserve durable serde compatibility: keep existing serialized field names and add `#[serde(default)]` for new fields on `history.jsonl`, `failed/`, `meeting_sessions/`, `perf.jsonl`, `StructuredItem`, and `.taskvoice.toml`.

## Testing

- Write behavioral tests through public interfaces and the isolated CLI/MCP harness (`tests/support/mod.rs`), asserting observable contracts, invariants, edge cases, failure modes, and both receipts and native Taskwarrior/durable file state (plus `task` subprocess counts where relevant). Avoid brittle mock-heavy tests coupled to private internals.
- Route all Taskwarrior writes through the recorded mutation service (`commit_batch_scoped` / `apply_recorded_change_scoped`).

## Performance

- Prioritize algorithmic clarity, bounded memory (e.g. audio chunk backpressure), and minimal `task` subprocess calls first.
- Require profiler or paired release-build benchmark evidence (`cargo flamegraph`, `samply`, or the paired timing method in [docs/contributing/performance-and-test-plan.md](docs/contributing/performance-and-test-plan.md)) before low-level micro-optimizations.

## Dependencies and Changelogs

- Prefer `std` or existing dependencies; check [deny.toml](deny.toml) license/source rules before adding crates.
- When upgrading major versions of core crates (`clap`, `reqwest`, `tokio`, `cpal`, `crossterm`, `serde`, `toml`, `thiserror`, or migrating `chrono` to `jiff`), inspect upstream changelogs for breaking changes, MSRV `1.89` impact, and newly available idioms or optimizations to adopt.

## Documentation, Privacy, and Presentation

- Follow [CONTRIBUTING.md](CONTRIBUTING.md#documentation)'s single-home rule: update public `///` docs (including `clap` `--help` comments), [config.example.toml](config.example.toml), [docs/architecture.md](docs/architecture.md), [README.md](README.md), and the relevant [docs/](docs/README.md) page in the same change whenever public APIs, module boundaries, CLI flags, MCP tools, or settings change.
- Never leak secrets, raw provider bodies, or transcripts into error messages, notifications, `perf.jsonl`, or `worker.log`. Pass untrusted text through `ui::sanitize_display_text`. Keep stdout for results/JSON/MCP protocol and stderr for interactive UI and warnings.

## Periodic Audits

On-demand deep review checklists live in `.agents/reviews/` (`architecture-audit.md`, `dependency-upgrade.md`, `perf-audit.md`). Load them only when explicitly running a periodic audit.
