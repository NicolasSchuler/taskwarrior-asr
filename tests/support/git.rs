//! Hermetic Git for tests, shared by `tests/support` and the crate's own unit tests
//! (`src/lib.rs` includes this file under `cfg(test)`).
//!
//! Throwaway test repositories must never read the developer's Git configuration: a global
//! `commit.gpgsign = true` would sign test commits with the developer's real key, or fail every
//! commit when that key is unavailable. [`isolate`] removes every inherited `GIT_*` variable
//! (including `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS` overrides and hook-provided `GIT_DIR`),
//! ignores the global and system configuration files, and sets an explicit identity with
//! signing off. Apply it to the binary under test too, so its own `git` children inherit it.

use std::path::Path;
use std::process::Command;

/// Name and address used for every test commit.
pub const TEST_IDENTITY: (&str, &str) = ("Taskvoice Test", "test@example.invalid");

/// Strip inherited Git environment and pin a hermetic configuration on `cmd`.
pub fn isolate(cmd: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let (name, email) = TEST_IDENTITY;
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        // Command-scope settings outrank the repository's own config, so signing stays off
        // and no template hooks run even if a test repository's config tried otherwise.
        .env("GIT_CONFIG_COUNT", "4")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "tag.gpgsign")
        .env("GIT_CONFIG_VALUE_1", "false")
        .env("GIT_CONFIG_KEY_2", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_2", "main")
        .env("GIT_CONFIG_KEY_3", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_3", "/dev/null")
}

/// A `git` command in `dir` with [`isolate`] applied.
pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    isolate(&mut cmd).current_dir(dir);
    cmd
}

/// Run hermetic `git <args>` in `dir`; panics with Git's stderr when it fails.
pub fn run(dir: &Path, args: &[&str]) {
    let out = command(dir).args(args).output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `git init -q` in an existing directory.
pub fn init(dir: &Path) {
    run(dir, &["init", "-q"]);
}

/// `git init`, then commit one file so `git rev-parse --short HEAD` resolves.
pub fn init_with_commit(dir: &Path, file: &str, contents: &str) {
    init(dir);
    std::fs::write(dir.join(file), contents).expect("write initial file");
    run(dir, &["add", file]);
    run(dir, &["commit", "-q", "-m", "init"]);
}
