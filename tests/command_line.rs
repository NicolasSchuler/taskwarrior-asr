//! The command line itself: what taskvoice does with words where a command belongs, with values
//! it changes, and with output nobody reads any more.
mod support;
use support::{IsolatedEnv, task_installed};

#[test]
fn words_typed_as_a_command_without_a_terminal_are_a_usage_error_naming_text() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .arg("send the draft tomorrow")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run `taskvoice text 'send the draft tomorrow'`"),
        "{stderr}"
    );
    assert!(out.stdout.is_empty());

    // Words that resemble a command are named as text all the same.
    let tips = |args: &[&str]| {
        let out = env
            .cmd()
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let stderr = tips(&["don't forget the PDF"]);
    assert!(stderr.contains("run `taskvoice text '"), "{stderr}");
    let stderr = tips(&["buy", "milk"]);
    assert!(
        stderr.contains("run `taskvoice text 'buy milk'`"),
        "{stderr}"
    );
    // Two words could be a mistyped command too, so both are named.
    let stderr = tips(&["fidnings", "diverged"]);
    assert!(stderr.contains("'findings'"), "{stderr}");
    assert!(
        stderr.contains("run `taskvoice text 'fidnings diverged'`"),
        "{stderr}"
    );

    // A mistyped command keeps clap's suggestion and gets no such tip.
    let out = env.cmd().arg("tody").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("'today'"), "{stderr}");
    assert!(!stderr.contains("taskvoice text"), "{stderr}");
}

#[test]
fn a_project_saved_in_another_form_is_named_on_stderr() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let out = env
        .cmd()
        .args(["add", "-p", "My Paper", "Draft the intro"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("note: project `My Paper` is saved as `My-Paper`"),
        "{stderr}"
    );
    assert_eq!(env.export()[0]["project"], "My-Paper");

    // `--json` keeps stdout clean; the note stays on stderr.
    let out = env
        .cmd()
        .args(["add", "--json", "-p", "My Paper", "Second"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
}

/// Run `args` with a standard output whose reader is already gone, as at the end of `| head -1`.
#[cfg(unix)]
fn with_closed_stdout(env: &IsolatedEnv, args: &[&str]) -> std::process::Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    env.cmd()
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_reader_that_stops_early_gets_no_broken_pipe_message() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    env.task(&[
        "add",
        "project:paper.ablation",
        "+finding",
        "LR 1e-2 diverged",
    ]);
    let printing: &[&[&str]] = &[
        &["completions", "zsh"],
        &["completions", "bash"],
        &["man"],
        &["--help"],
        &["findings"],
        &["findings", "--json"],
        &["status"],
        &["status", "--json"],
        &["context"],
        &["context", "--format", "json"],
        &["digest"],
        &["standup"],
        &["perf"],
        &["spellings"],
        &["config", "path"],
        &["config", "get"],
        &["config", "example"],
        &["trust", "--list"],
        &["install", "claude"],
        &["install", "shell"],
        &["meeting", "list"],
        &["retry", "--list"],
        &["today"],
        &["undo", "--dry-run"],
    ];
    for args in printing {
        let out = with_closed_stdout(&env, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("Broken pipe") && !stderr.contains("panicked"),
            "{args:?}: {stderr}"
        );
        assert!(stderr.is_empty(), "{args:?} printed: {stderr}");
        // A command that only prints succeeded; one that holds a screen or a write keeps
        // exit code 1, without a message.
        let code = out.status.code();
        assert!(
            code == Some(0) || code == Some(1),
            "{args:?}: {:?}",
            out.status
        );
    }
    for args in [
        &["completions", "zsh"][..],
        &["findings"],
        &["context"],
        &["man"],
    ] {
        assert!(with_closed_stdout(&env, args).status.success(), "{args:?}");
    }

    // A change that was saved still says so: the receipt is the only record of it.
    let out = with_closed_stdout(&env, &["add", "Write the abstract"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Do not repeat the change"), "{stderr}");
    assert_eq!(env.export().len(), 3);
}

#[test]
fn ask_without_a_question_or_a_terminal_refuses_before_the_microphone() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .arg("ask")
        // Should the refusal ever break, this fails on a missing device instead of recording.
        .env("TASKVOICE_AUDIO_DEVICE", "taskvoice-test-no-such-device")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("taskvoice ask \""), "{stderr}");
    assert!(!stderr.contains("Recording"), "{stderr}");
    assert!(!stderr.contains("device"), "{stderr}");
}

#[test]
fn a_missing_task_and_an_undo_conflict_are_named_by_their_number() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let out = env.cmd().args(["done", "99"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error: no task #99"), "{stderr}");
    assert!(!stderr.contains("taskwarrior command failed"), "{stderr}");
    assert!(stderr.contains("hint:"), "{stderr}");

    let added = env
        .cmd()
        .args(["add", "--json", "Edited elsewhere"])
        .output()
        .unwrap();
    assert!(added.status.success(), "{added:?}");
    let batch: serde_json::Value = serde_json::from_slice(&added.stdout).unwrap();
    let uuid = batch["items"][0]["uuid"].as_str().unwrap().to_owned();
    env.task(&[&uuid, "modify", "priority:H"]);
    let out = env.cmd().arg("undo").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("undo conflict for task #1:"), "{stderr}");
    assert!(!stderr.contains(&uuid), "{stderr}");

    // Done tasks have no number: their text names them.
    env.task(&[&uuid, "modify", "priority:"]);
    env.task(&[&uuid, "done"]);
    let out = env.cmd().args(["done", &uuid]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("task \"Edited elsewhere\" is already done"),
        "{stderr}"
    );
}

/// What is wrong with the input is said before what the terminal lacks, and a command that only
/// asks questions says that it needs a terminal instead of printing the first of them.
#[test]
fn without_a_terminal_the_actual_problem_is_named() {
    let env = IsolatedEnv::new("unused", "unused");
    for (args, code, message) in [
        (
            &["inbox", "nosuch"][..],
            1,
            "no inbox capture matching `nosuch`",
        ),
        (&["inbox"], 0, "The inbox is empty.   Captures you queue"),
        (
            &["inbox", "2"],
            1,
            "there is no capture 2: the inbox is empty",
        ),
        (&["text"], 1, "text input cannot be empty"),
        (&["text", "Buy milk"], 1, "--yes"),
        (
            &["init"],
            1,
            "`taskvoice init` asks questions, so it needs a terminal",
        ),
    ] {
        let out = env
            .cmd()
            .stdin(std::process::Stdio::null())
            .args(args)
            .output()
            .unwrap();
        let shown = [&out.stdout[..], &out.stderr[..]].concat();
        let shown = String::from_utf8_lossy(&shown).replace('\n', " ");
        assert_eq!(out.status.code(), Some(code), "{args:?}: {shown}");
        assert!(shown.contains(message), "{args:?}: {shown}");
    }
}

/// A search that finds nothing repeats what was searched for: there may be other findings.
#[test]
fn findings_that_match_nothing_name_the_search() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    for (args, message) in [
        (
            &["findings", "learning", "rate"][..],
            "matches \"learning rate\".",
        ),
        (&["findings", "--tag", "opt"], "matches these filters."),
        (&["findings"], "No logged +finding entries found"),
    ] {
        let out = env.cmd().args(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains(message), "{out:?}");
    }
}

/// On a Friday, `add --due friday` means the Friday a week later.
#[test]
fn a_weekday_is_the_next_such_day_and_never_today() {
    if !task_installed() {
        return;
    }
    use chrono::{Datelike, Days, Local};
    let env = IsolatedEnv::new("unused", "unused");
    let before = Local::now().date_naive();
    let names = [
        before.weekday().to_string(),
        format!("{:?}", before.succ_opt().unwrap().weekday()),
    ];
    for name in &names {
        let out = env
            .cmd()
            .args(["add", "--due", &name.to_lowercase(), name])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    // The day may change while the test runs.
    if Local::now().date_naive() != before {
        return;
    }
    let tasks = env.export();
    for (name, days) in names.iter().zip([7, 1]) {
        let task = tasks.iter().find(|t| t["description"] == **name).unwrap();
        let due =
            chrono::NaiveDateTime::parse_from_str(task["due"].as_str().unwrap(), "%Y%m%dT%H%M%SZ")
                .unwrap()
                .and_utc()
                .with_timezone(&Local)
                .date_naive();
        assert_eq!(due, before + Days::new(days), "{name}");
    }
}

/// Without a terminal `try` refuses, after deleting the practice folder a killed `try`
/// left behind; its hidden tour refuses to run outside a practice folder, so it can never add
/// practice tasks to the user's own list.
#[test]
fn try_needs_a_terminal_and_its_tour_never_runs_on_the_users_tasks() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let temp = tempfile::TempDir::new().unwrap();
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    exited.wait().unwrap();
    let abandoned = temp.path().join(format!("taskvoice-try-{}-0", exited.id()));
    std::fs::create_dir(&abandoned).unwrap();
    std::fs::write(abandoned.join(".taskvoice-try"), "").unwrap();

    let out = env
        .cmd()
        .env("TMPDIR", temp.path())
        .arg("try")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(!abandoned.exists());

    let out = env
        .cmd()
        .args(["_try-tour", "--dir"])
        .arg(temp.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("run `taskvoice try`"), "{stderr}");
    assert!(env.export().is_empty());
}
