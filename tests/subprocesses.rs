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
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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
    assert!(shown.contains("1 open"), "{shown}");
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
    assert!(global.contains("[all projects]"), "{global}");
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
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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

#[test]
fn add_prints_its_receipt_before_refreshing_the_markdown_mirror() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    if !task_installed() {
        return;
    }
    // The repository's `.taskvoice.toml` asks for a mirror in `.taskvoice/TASKS.md`.
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let gate = env.state_dir.join("release-mirror");
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v task"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    // A `task` that holds the mirror's read of pending tasks until the test releases it.
    let script = env.state_dir.join("task-holding-the-mirror");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = status:pending ]; then\n    n=0; while [ ! -e '{gate}' ] && [ $n -lt 6000 ]; do sleep 0.02; n=$((n+1)); done\n  fi\ndone\nexec '{real}' \"$@\"\n",
            gate = gate.display(),
            real = real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = env
        .cmd()
        .args(["add", "Check the receipt order"])
        .env("TASKVOICE_TASK_BIN", &script)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let _ = tx.send(line.unwrap());
        }
    });
    // The stand-in holds the mirror far longer than this wait, so a receipt printed after the
    // mirror cannot arrive in time.
    let receipt = rx.recv_timeout(support::wait::PATIENCE);
    std::fs::write(&gate, "").unwrap();
    let receipt = receipt.expect("the receipt arrives while the mirror is still waiting");
    assert!(receipt.contains("Check the receipt order"), "{receipt}");
    assert!(child.wait().unwrap().success());
    let mirror = std::fs::read_to_string(env.repo.join(".taskvoice/TASKS.md")).unwrap();
    assert!(mirror.contains("Check the receipt order"), "{mirror}");
}

/// A new task or finding and its notes cost one `task import`, not `add` or `log` plus one
/// `annotate` per note, and Taskwarrior stores the same fields `task add` would.
#[test]
fn new_tasks_and_findings_are_written_with_their_notes_by_one_task_run() {
    use std::fs::OpenOptions;
    use std::io::Write;
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    // `--global` must still keep Taskwarrior's default project away, as `project:` did.
    writeln!(
        OpenOptions::new().append(true).open(&env.taskrc).unwrap(),
        "default.project=inbox"
    )
    .unwrap();
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&env.repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let todo = [
        "add",
        "Rerun the baseline",
        "--due",
        "2027-01-15T09:30",
        "--wait",
        "2027-01-10",
        "--priority",
        "H",
        "-t",
        "gpu",
    ];
    for args in [
        &todo[..],
        &["note", "The tokenizer drops accents", "-t", "data"],
        &["add", "--global", "Renew the lab license"],
    ] {
        let mut cmd = without_terminal(&env);
        let log = env.log_subprocesses(&mut cmd, &["task"]);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        let calls = log.calls("task");
        let writes: Vec<&String> = calls
            .iter()
            .filter(|call| {
                call.split_whitespace()
                    .any(|word| matches!(word, "import" | "add" | "log" | "annotate"))
            })
            .collect();
        assert_eq!(
            writes,
            [
                "rc.confirmation=no rc.bulk=0 rc.context=none rc.date.iso=yes rc.verbose=nothing rc.recurrence.confirmation=no rc.default.project= import"
            ],
            "{args:?}"
        );
    }

    let tasks = env.export();
    let find = |description: &str| {
        tasks
            .iter()
            .find(|task| task["description"] == description)
            .unwrap_or_else(|| panic!("{description} missing from {tasks:?}"))
            .clone()
    };
    // The same task added by hand, for comparison (a date alone means 09:00, and the
    // repository's settings add the tag `research`).
    env.task(&[
        "add",
        "project:paper.ablation",
        "due:2027-01-15T09:30:00",
        "wait:2027-01-10T09:00:00",
        "priority:H",
        "+gpu",
        "+research",
        "--",
        "By hand",
    ]);
    let by_hand = env
        .export()
        .into_iter()
        .find(|task| task["description"] == "By hand")
        .unwrap();
    let imported = find("Rerun the baseline");
    for field in ["status", "project", "due", "wait", "priority", "tags"] {
        assert_eq!(imported[field], by_hand[field], "{field}: {imported}");
    }
    assert!(imported["id"].as_u64().unwrap() > 0, "{imported}");

    let finding = find("The tokenizer drops accents");
    assert_eq!(finding["status"], "completed", "{finding}");
    assert!(finding["end"].is_string(), "{finding}");
    assert_eq!(finding["project"], "paper.ablation");
    assert!(
        finding["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tag| tag == "data"),
        "{finding}"
    );
    let notes: Vec<&str> = finding["annotations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["description"].as_str().unwrap())
        .collect();
    assert_eq!(notes, [format!("git: main@{}", head.trim())]);

    let global = find("Renew the lab license");
    assert!(global.get("project").is_none(), "{global}");
}

/// Without a configuration file, Taskwarrior 2.x creates a sample one and a data folder when told
/// not to ask (`rc.confirmation=no`), where 3.x refuses. Every call then leaves that switch out,
/// so both refuse, nothing is created, and the command says what to do.
#[test]
fn a_missing_taskwarrior_configuration_is_reported_and_never_created() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let missing = env.repo.join("no-such-taskrc");
    for args in [
        &["status", "--json"][..],
        &["add", "--", "Email the reviewers"],
    ] {
        let mut cmd = without_terminal(&env);
        let log = env.log_subprocesses(&mut cmd, &["task"]);
        let out = cmd.env("TASKRC", &missing).args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} {out:?}");
        assert!(stderr.contains("run `task` once"), "{args:?}: {stderr}");
        assert!(!missing.exists(), "{args:?} created the configuration file");
        let calls = log.calls("task");
        assert!(!calls.is_empty(), "{args:?}");
        for call in calls {
            assert!(!call.contains("rc.confirmation=no"), "{args:?}: {call}");
        }
    }
}
