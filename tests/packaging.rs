//! Files that packages ship next to the binary: shell completions and man pages generated from
//! the CLI definition (`taskvoice completions`, `taskvoice man`), and the MCP Registry entry
//! (`server.json`).

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::json;
use support::IsolatedEnv;

/// Every visible top-level command, as `taskvoice --help` lists it.
const COMMANDS: &[&str] = &[
    "init",
    "try",
    "doctor",
    "config",
    "trust",
    "record",
    "text",
    "meeting",
    "add",
    "note",
    "toggle",
    "inbox",
    "import",
    "today",
    "triage",
    "done",
    "pause",
    "resume",
    "undo",
    "retry",
    "ask",
    "findings",
    "status",
    "digest",
    "standup",
    "perf",
    "context",
    "spellings",
    "harvest",
    "mcp",
    "install",
    "completions",
    "man",
];

/// An isolated environment whose config file does not parse and whose state directory does not
/// exist: generating completions or man pages must need neither.
fn env_without_usable_config() -> IsolatedEnv {
    let env = IsolatedEnv::new("unused", "unused");
    fs::write(&env.config_path, "this is [not toml").unwrap();
    fs::remove_dir_all(&env.state_dir).unwrap();
    env
}

fn run(env: &IsolatedEnv, args: &[&str]) -> Output {
    let out = env.cmd().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
    out
}

fn shell_available(shell: &str) -> bool {
    let ok = Command::new(shell)
        .args(["-c", "exit 0"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !ok {
        eprintln!("SKIPPED ({shell} not installed): completion loading check");
    }
    ok
}

#[test]
fn completions_for_every_shell_need_no_config_and_list_every_visible_command() {
    let env = env_without_usable_config();
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let out = run(&env, &["completions", shell]);
        let script = String::from_utf8(out.stdout).unwrap();
        for command in COMMANDS {
            assert!(script.contains(command), "{shell}: `{command}` missing");
        }
        for flag in ["no-project", "instructions", "lock-project"] {
            assert!(script.contains(flag), "{shell}: `--{flag}` missing");
        }
        for hidden in [
            "capture-worker",
            "_try-tour",
            "subcmd___harvest",
            " _harvest",
            "'_harvest'",
            "\"_harvest\"",
        ] {
            assert!(
                !script.contains(hidden),
                "{shell} offers the internal command `{hidden}`"
            );
        }
    }
    assert!(!env.state_dir.exists(), "completions created the state dir");

    let unknown = env.cmd().args(["completions", "tcsh"]).output().unwrap();
    assert_eq!(unknown.status.code(), Some(2), "{unknown:?}");
}

#[test]
fn bash_completion_loads_in_a_clean_shell_and_completes_commands_and_values() {
    if !shell_available("bash") {
        return;
    }
    let env = env_without_usable_config();
    let script = env._tmp.path().join("taskvoice.bash");
    fs::write(&script, run(&env, &["completions", "bash"]).stdout).unwrap();

    // `complete_words WORD...` runs the completion function as Bash would for the last word.
    let probe = r#"
source "$1" || exit 1
complete -p taskvoice || exit 1
complete_words() {
  COMP_WORDS=("$@"); COMP_CWORD=$(($# - 1)); COMPREPLY=()
  _taskvoice taskvoice "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD - 1]}" 2>/dev/null
  printf '%s ' "${COMPREPLY[@]}"; echo
}
complete_words taskvoice mee
complete_words taskvoice completions ''
complete_words taskvoice install ''
complete_words taskvoice meeting ''
"#;
    let out = Command::new("bash")
        .args(["--norc", "--noprofile", "-c", probe, "probe"])
        .arg(&script)
        .env_clear()
        .env("HOME", env._tmp.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[0].contains("-F _taskvoice") && lines[0].ends_with(" taskvoice"),
        "{stdout}"
    );
    assert_eq!(lines[1].trim(), "meeting meet", "{stdout}");
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        assert!(lines[2].split(' ').any(|w| w == shell), "{stdout}");
    }
    for target in ["kitty", "shell", "hotkey", "agy", "skill"] {
        assert!(lines[3].split(' ').any(|w| w == target), "{stdout}");
    }
    for sub in ["list", "show", "reprocess", "delete"] {
        assert!(lines[4].split(' ').any(|w| w == sub), "{stdout}");
    }
}

#[test]
fn zsh_completion_registers_under_compinit_in_a_clean_shell() {
    if !shell_available("zsh") {
        return;
    }
    let env = env_without_usable_config();
    let script = env._tmp.path().join("_taskvoice");
    fs::write(&script, run(&env, &["completions", "zsh"]).stdout).unwrap();

    let probe = r#"autoload -Uz compinit && compinit -u -d "$HOME/.zcompdump" && source "$1" && print -r -- "${_comps[taskvoice]}""#;
    let out = Command::new("zsh")
        .args(["-f", "-c", probe, "probe"])
        .arg(&script)
        .env_clear()
        .env("HOME", env._tmp.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "_taskvoice");
}

#[test]
fn man_prints_the_main_page_or_writes_one_page_per_command() {
    let env = env_without_usable_config();
    let page = String::from_utf8(run(&env, &["man"]).stdout).unwrap();
    assert!(
        page.contains(".TH taskvoice 1 \"\" \"taskvoice "),
        "{}",
        &page[..200]
    );
    assert!(
        page.contains(".SH NAME\ntaskvoice \\- Turn speech"),
        "{page}"
    );
    assert!(page.contains(".SH SUBCOMMANDS"), "{page}");
    for command in COMMANDS {
        assert!(
            page.contains(&format!("taskvoice\\-{command}(1)")),
            "`{command}` missing from SUBCOMMANDS"
        );
    }
    for hidden in ["capture\\-worker", "_harvest", "_try\\-tour"] {
        assert!(!page.contains(hidden), "{page}");
    }
    // The environment variable is named, never its value.
    assert!(page.contains("TASKVOICE_CONFIG"), "{page}");
    assert!(!page.contains(&env.config_path.display().to_string()));

    let dir = env._tmp.path().join("share/man/man1");
    let out = run(&env, &["man", "--dir", dir.to_str().unwrap()]);
    let pages = fs::read_dir(&dir).unwrap().count();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("Wrote {pages} man pages to {}\n", dir.display())
    );
    for command in COMMANDS {
        assert_page(&dir, &format!("taskvoice-{command}.1"));
    }
    assert_page(&dir, "taskvoice-meeting-list.1");
    assert_eq!(
        fs::read(dir.join("taskvoice.1")).unwrap(),
        page.as_bytes(),
        "`man` and `man --dir` disagree on taskvoice.1"
    );
    assert!(!env.state_dir.exists(), "man created the state dir");
}

fn assert_page(dir: &Path, name: &str) {
    let text = fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(text.contains(".SH SYNOPSIS"), "{name}");
}

/// `server.json` is what `mcp-publisher publish` sends to the MCP Registry. It must describe the
/// crate as released, and the registry only accepts it if the crate's README on crates.io
/// carries the server name as visible text (crates.io drops HTML comments).
#[test]
fn mcp_registry_entry_matches_the_crate_and_the_readme() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let server: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("server.json")).unwrap()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        server["version"], version,
        "bump the versions in server.json together with Cargo.toml"
    );
    assert_eq!(
        server["packages"],
        json!([{
            "registryType": "cargo",
            "identifier": env!("CARGO_PKG_NAME"),
            "version": version,
            "transport": {"type": "stdio"},
            "packageArguments": [{"type": "positional", "value": "mcp"}],
        }])
    );
    assert_eq!(server["repository"]["url"], env!("CARGO_PKG_REPOSITORY"));
    assert_eq!(
        server["websiteUrl"],
        env!("CARGO_PKG_HOMEPAGE"),
        "the published guides"
    );
    let description = server["description"].as_str().unwrap();
    assert!(description.chars().count() <= 100, "the registry's limit");

    let name = server["name"].as_str().unwrap();
    assert!(name.starts_with("io.github.NicolasSchuler/"), "{name}");
    let token = format!("mcp-name: {name}");
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    let line = readme
        .lines()
        .find(|line| line.contains(&token))
        .expect("README.md must name the server for the MCP Registry");
    assert!(
        !line.contains("<!--"),
        "crates.io drops HTML comments: {line}"
    );
    let after = &line[line.find(&token).unwrap() + token.len()..];
    assert!(
        after.is_empty() || after.starts_with(['`', ' ', '<']),
        "the name must end at a space, tag or line end: {line}"
    );

    // The package argument starts the stdio server.
    let env = env_without_usable_config();
    run(&env, &["mcp", "--help"]);
}

/// The pictures in `docs/assets/` and the scripts that record them (`demo/`) stay out of the
/// published crate: `cargo package --list` follows `package.exclude`, and the guides link the
/// pictures on GitHub and the website instead.
#[test]
fn the_published_crate_leaves_out_the_pictures_and_their_recording_scripts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Table = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let exclude: Vec<&str> = manifest["package"]["exclude"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry.as_str())
        .collect();
    for dir in ["docs/assets/", "demo/"] {
        assert!(exclude.contains(&dir), "{dir} is not in package.exclude");
    }
    let mut pending = vec![root.join("docs")];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| {
                ["gif", "png", "jpg", "webp", "cast"].contains(&ext.to_str().unwrap_or(""))
            }) {
                assert!(
                    path.starts_with(root.join("docs/assets")),
                    "{} is a picture outside docs/assets/, so the crate would ship it",
                    path.display()
                );
            }
        }
    }
}
