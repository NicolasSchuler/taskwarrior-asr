# Dependency Upgrade & Hygiene Checklist (On-Demand)

Run this audit when reviewing Dependabot PRs, upgrading core crates, or auditing supply-chain hygiene.

## 1. Automated Inventory

Run `just deps` (or individually):

```bash
cargo deny check
cargo machete
cargo outdated --root-deps-only
```

Also inspect [Cargo.toml](../../Cargo.toml), [deny.toml](../../deny.toml), and [.github/dependabot.yml](../../.github/dependabot.yml).

## 2. Evaluation Checks

- **Unused or redundant crates:** Remove unused dependencies flagged by `cargo machete` and verify whether any small helper crate can be replaced by Rust `std` (up to MSRV `1.89`).
- **Advisories, licenses, and duplicates:** Review `cargo deny` warnings (especially `multiple-versions` duplicates) and re-evaluate every ignored advisory in [deny.toml](../../deny.toml) (e.g., `RUSTSEC-2026-0543` tracking `chrono` → `jiff`).
- **Core major-version upgrades:** For major releases of core crates (`clap`, `reqwest`, `tokio`, `cpal`, `crossterm`, `serde`, `toml`, `thiserror`, `chrono`/`jiff`, `hound`), read upstream release notes / changelogs before editing `Cargo.toml`:
  1. Breaking API or behavioral changes (TLS/HTTP redirect defaults, terminal event flags, audio sample formats, error types).
  2. Minimum Supported Rust Version (MSRV) impact against `rust-version = "1.89"`.
  3. Newly available idioms, feature flags, or performance improvements worth adopting in the same PR.
- **Feature minimization:** Check that `default-features = false` stays tight on `chrono`, `crossterm`, `reqwest`, and `tokio`, and that `[profile.release]` keeps unwinding panics enabled.

## 3. Verification Before Merging Upgrades

1. Run `just check` and `just msrv` (Rust `1.89.0`).
2. Re-run `cargo deny check` and confirm no new disallowed licenses or duplicate heavy transitive trees were introduced.
3. Summarize adopted changelog improvements, MSRV checks, and any deferred upgrades with rationale.
