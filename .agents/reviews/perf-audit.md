# Performance Audit Checklist (On-Demand)

Run this audit when investigating slow commands, excessive `task` subprocesses, memory growth, or test-suite latency. **Do not propose low-level micro-optimizations without measurement evidence.**

## 1. Required Evidence Before Proposing Changes

Gather concrete numbers first using the methodology in [docs/contributing/performance-and-test-plan.md](../../docs/contributing/performance-and-test-plan.md):

1. **Workload parameters:** Exact fixture scale (open tasks, completed tasks, findings, `history.jsonl` / `perf.jsonl` line counts, audio duration and sample rate, Review candidate count).
2. **Release-build timings:** Paired alternating runs of baseline vs. candidate release binaries (`cargo build --release`) after warm-up, verifying identical outputs before comparing medians.
3. **Subprocess & I/O counts:** Exact count of native `task` invocations per command and file reads/writes in the hot path.
4. **CPU / memory profile (for CPU or RAM hot paths):** Output from `cargo flamegraph`, `samply`, or isolated component benchmarks naming the hot functions and percentage of total time/allocations.

## 2. Audit Priorities (Highest Leverage First)

1. **Subprocess & query cost:** Can redundant `task` exports or per-item subprocesses be skipped, narrowed with native filters, or batched (e.g., single preflight UUID export, skipping findings when Review cards are hidden)?
2. **Algorithmic complexity & repeated work:** Check for quadratic scans, repeated tokenization/ranking (`src/text.rs`, `src/application/review.rs`), repeated date parsing or clock reads per list, or re-parsing full JSONL files (`history.jsonl`, `perf.jsonl`) when only the tail is needed.
3. **Memory bounds & streaming:** Verify `src/audio.rs` chunked capture stays bounded under a stalled spooler and callbacks never block; verify `perf.jsonl` rotation remains bounded by bytes and rows.
4. **Test feedback speed:** Identify slow tests in `tests/` (excessive `task add` setup calls vs. bulk `task import`) without relaxing behavioral assertions.

## 3. Output Format

Present: (a) baseline measurements and hot functions/subprocess counts, (b) candidate algorithmic or I/O changes ordered by expected impact, (c) regression tests asserting output parity and subprocess counts (never wall-clock assertions in CI tests).
