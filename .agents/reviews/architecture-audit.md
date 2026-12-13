# Architecture Audit Checklist (On-Demand)

Run this audit periodically or after major multi-module changes. Inspect architecture docs, public skeletons, and the module import graph first—avoid reading full function bodies unless a boundary violation is suspected.

## 1. Inputs to Gather First

1. Read [docs/architecture.md](../../docs/architecture.md) and [src/lib.rs](../../src/lib.rs).
2. Extract the production `crate::` import graph across `src/` (excluding `#[cfg(test)]` and `tests.rs`).
3. List `pub mod`, `pub use`, traits, and `#[allow(clippy::too_many_arguments)]` across `src/`.
4. List modules containing production `async fn`.

## 2. Checks

- **Dependency direction:** Verify foundation modules (`domain`, `state`, `http`) have zero internal crate imports, and that adapters/stores (`taskwarrior`, `history`, `recovery`, `in_flight`, `asr`, `llm`, `audio`, `context`) do not import `application`, `commands`, `cli`, `ui`, or `toggle`. Confirm `taskwarrior.rs` references to `history`/`planning` remain re-exports only.
- **Public surface & visibility:** Flag newly widened `pub` items that should be private or `pub(crate)`, broken compatibility re-exports, or unguarded serde renames on durable files (`history.jsonl`, `failed/`, `meeting_sessions/`, `perf.jsonl`, `.taskvoice.toml`).
- **Extension axes vs. bloat:** Check new traits/abstractions against the declared **Axes of change** and **Non-extension points** in [docs/architecture.md](../../docs/architecture.md). Flag speculative wrappers (e.g., generic task store or provider SDK traits) and conversely flag 3+ repeated mode/strategy `match` chains that merit extraction.
- **Data clumps & error typing:** Audit new or growing `#[allow(clippy::too_many_arguments)]` sites and parameter lists with 3+ co-traveling inputs; check that `src/main.rs` still maps hints by error type rather than message strings, and that `ItemKind` still excludes `Delete`.
- **Invariants & boundaries:** Verify Unix lock ordering (`retry.lock` → meeting session lock → `history.lock`), no locks held across LLM calls or Review, sync/async boundaries intact, and all Taskwarrior writes routed through `commit_batch_scoped` / `apply_recorded_change_scoped`.
- **Doc drift:** Confirm [docs/architecture.md](../../docs/architecture.md) still matches actual file ownership and module layout.

## 3. Output Format

Report findings grouped by severity (**Boundary violation**, **Public API / compat risk**, **Structural drift / cleanup**) with exact file paths, offending imports or signatures, and minimal targeted fixes. Do not refactor unrelated code during an audit.
