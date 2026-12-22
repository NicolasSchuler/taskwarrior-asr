//! The command line itself: what taskvoice does with words where a command belongs, with values
//! it changes, and with output nobody reads any more.
mod support;
use support::{IsolatedEnv, task_installed};

#[test]
fn words_typed_as_a_command_without_a_terminal_are_a_usage_error_naming_text() {
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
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

    // A mistyped command keeps clap's suggestion and gets no such tip.
    let out = env.cmd().arg("tody").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("a similar subcommand exists: 'today'"),
        "{stderr}"
    );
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
