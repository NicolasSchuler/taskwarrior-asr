//! How many `task`, `git` and `tput` processes a command starts: exact counts, unaffected by
//! machine load, for the paths a shell prompt, a hotkey daemon or an agent runs often.
mod support;

use std::process::Command;
use support::{IsolatedEnv, task_installed};

/// `env.cmd()` without a controlling terminal, like a hotkey daemon, cron or an agent's shell.
fn without_terminal(env: &IsolatedEnv) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = env.cmd();
    // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd
}

#[test]
fn commands_without_a_terminal_do_not_run_tput() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    for args in [
        &["status", "--oneline"][..],
        &["status", "--json"],
        &["findings"],
    ] {
        let mut cmd = without_terminal(&env);
        let log = env.log_subprocesses(&mut cmd, &["tput"]);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        assert_eq!(log.count("tput"), 0, "{args:?}: {:?}", log.calls("tput"));
    }
}
