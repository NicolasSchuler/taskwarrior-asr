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
