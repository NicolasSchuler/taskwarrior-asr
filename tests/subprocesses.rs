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

#[test]
fn a_repeated_status_in_the_cooldown_runs_neither_git_nor_task() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    env.task(&["add", "project:paper.ablation", "--", "Rerun the baseline"]);
    let status = |dir: &std::path::Path, extra: &[&str]| {
        let mut cmd = without_terminal(&env);
        let log = env.log_subprocesses(&mut cmd, &["git", "task"]);
        let out = cmd
            .current_dir(dir)
            .args(["status", "--oneline", "--cooldown", "60m"])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let counts = (log.count("git"), log.count("task"));
        log.clear();
        (String::from_utf8_lossy(&out.stdout).into_owned(), counts)
    };
    // Outside the window: one `git rev-parse` (no separate short-SHA call) and one export.
    let (shown, counts) = status(&env.repo, &[]);
    assert!(shown.contains("1 ready"), "{shown}");
    assert_eq!(counts, (1, 1));
    // Again in the same folder: nothing runs.
    assert_eq!(status(&env.repo, &[]), (String::new(), (0, 0)));
    // Another folder of the same repository: Git names the scope, whose stamp is fresh.
    let sub = env.repo.join("figures");
    std::fs::create_dir_all(&sub).unwrap();
    assert_eq!(status(&sub, &[]), (String::new(), (1, 0)));
    assert_eq!(status(&sub, &[]), (String::new(), (0, 0)));
    // Another scope from the same folder is not covered by either stamp.
    let (global, counts) = status(&env.repo, &["--no-project"]);
    assert!(global.contains("[global]"), "{global}");
    assert_eq!(counts, (0, 1));
    let (other, counts) = status(&env.repo, &["-p", "other"]);
    assert!(other.contains("[other]") || other.is_empty(), "{other}");
    assert_eq!(counts, (1, 1));
}

#[test]
fn only_findings_read_the_commit_for_their_git_annotation() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&env.repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    for (args, git_calls) in [
        (&["add", "Rerun the baseline"][..], 1),
        (&["note", "The tokenizer drops accents"], 2),
        (&["findings"], 1),
    ] {
        let mut cmd = without_terminal(&env);
        let log = env.log_subprocesses(&mut cmd, &["git"]);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        assert_eq!(
            log.count("git"),
            git_calls,
            "{args:?}: {:?}",
            log.calls("git")
        );
    }
    let finding = env
        .export()
        .into_iter()
        .find(|task| task["description"] == "The tokenizer drops accents")
        .unwrap();
    let notes: Vec<&str> = finding["annotations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["description"].as_str().unwrap())
        .collect();
    assert_eq!(notes, [format!("git: main@{}", head.trim())]);
}
