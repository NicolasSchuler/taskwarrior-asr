# Default recipe runs the full local verification gate.
default: check

# Single pre-finish verification gate: formatting, clippy (also without the microphone), public and
# private rustdoc, tests, doc links, unused deps.
check:
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo clippy --locked --all-targets --no-default-features -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked --document-private-items
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        CI=1 cargo nextest run --locked && cargo test --locked --doc; \
    else \
        CI=1 cargo test --locked; \
    fi
    bash scripts/check-docs.sh
    cargo machete

# Build the searchable docs and Markdown mirror, then check local links.
docs:
    bash scripts/check-docs.sh

# Dependency hygiene: advisories/licenses, unused crates, and outdated root dependencies.
deps:
    cargo deny check
    cargo machete
    cargo outdated --root-deps-only

# Verify compilation on the minimum supported Rust version (1.89.0).
msrv:
    cargo +1.89.0 check --locked --all-targets

# Line coverage across the full test suite (requires Taskwarrior and cargo-llvm-cov).
cov:
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        CI=1 cargo llvm-cov nextest --locked --summary-only; \
    else \
        CI=1 cargo llvm-cov --locked --summary-only; \
    fi

# Trim stale Cargo build artifacts without a full `cargo clean`.
cache-sweep days="3" max_size="2GB":
    @if [ -d target ]; then \
        find target -mindepth 4 -maxdepth 4 -path 'target/*/build/*/*' -type d -mtime +{{days}} -exec rm -rf {} + 2>/dev/null || true; \
        find target -mindepth 3 -maxdepth 3 -path 'target/*/incremental/*' -type d -mtime +{{days}} -exec rm -rf {} + 2>/dev/null || true; \
    fi
    @if command -v cargo-sweep >/dev/null 2>&1; then \
        cargo sweep --time {{days}}; \
        cargo sweep --maxsize {{max_size}}; \
    fi

# Remove all local build, coverage, docs, and linter cache artifacts.
clean:
    cargo clean
    rm -rf book .ruff_cache *.profraw *.profdata
