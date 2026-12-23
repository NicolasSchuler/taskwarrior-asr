//! `taskvoice install`: agent registration through fake agent commands, JSON settings edited in
//! a temporary home folder, and the shell hooks run in the real shells installed here.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use support::{IsolatedEnv, git, mcp_calls, task_installed};

/// A folder with fake `claude`, `codex`, `gemini` and `agy` commands that log their arguments
/// to `calls.log` next to them; `codex` fails. The `PATH` to use holds only it and the system
/// folders, so no real agent is ever reached.
fn fake_agents(root: &Path) -> (PathBuf, String) {
    let bin = root.join("fake-bin");
    fs::create_dir_all(&bin).unwrap();
    let log = root.join("calls.log");
    for (name, exit) in [("claude", 0), ("codex", 3), ("gemini", 0), ("agy", 0)] {
        let script = bin.join(name);
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s %s\\n' {name} \"$*\" >> '{}'\nexit {exit}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    (log, format!("{}:/usr/bin:/bin", bin.display()))
}

fn install(env: &IsolatedEnv, path: &str, args: &[&str]) -> Output {
    let mut cmd = env.cmd();
    cmd.env("PATH", path).arg("install").args(args);
    cmd.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `install` alone answers with the targets by what they are for; it stays a usage error (exit
/// code 2, on stderr), so a script that forgot the target still notices.
#[test]
fn install_lists_the_targets_and_the_hotkey_tools() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let run = |args: &[&str]| install(&env, "/usr/bin:/bin", args);

    for args in [&[][..], &["--apply"]] {
        let list = run(args);
        assert_eq!(list.status.code(), Some(2), "{list:?}");
        assert!(list.stdout.is_empty(), "{list:?}");
        let list = text(&list.stderr);
        assert!(!list.contains("error:"), "{list}");
        for shown in [
            "\nStart a capture with a key:\n  hotkey ",
            "\n  shell ",
            "\n  claude-desktop ",
            "\n  codex-harvest ",
            "taskvoice install --help",
        ] {
            assert!(list.contains(shown), "{shown}: {list}");
        }
    }

    let tools = run(&["hotkey"]);
    assert!(tools.status.success(), "{tools:?}");
    let tools = text(&tools.stdout);
    assert!(
        tools.contains("taskvoice install hotkey --tool "),
        "{tools}"
    );
    assert!(!tools.contains(" toggle\n"), "no recipe yet: {tools}");

    let recipe = run(&["hotkey", "--tool", "sway"]);
    assert!(recipe.status.success(), "{recipe:?}");
    let recipe = text(&recipe.stdout);
    let exe = env!("CARGO_BIN_EXE_taskvoice");
    assert!(
        recipe.contains(&format!("bindsym $mod+Shift+v exec {exe} toggle\n")),
        "{recipe}"
    );
    assert!(!recipe.contains("hl.bind"), "one recipe only: {recipe}");

    let misplaced = run(&["tmux", "--tool", "sway"]);
    assert_eq!(misplaced.status.code(), Some(2), "{misplaced:?}");
    assert!(
        text(&misplaced.stderr).contains("`--tool` only applies to `taskvoice install hotkey`"),
        "{misplaced:?}"
    );
}

#[test]
fn agent_commands_are_run_once_and_never_over_a_different_entry() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let home = env._tmp.path();
    let (log, path) = fake_agents(home);
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_taskvoice"));

    // Without --apply it prints the command and runs nothing.
    let printed = install(&env, &path, &["claude"]);
    assert!(printed.status.success(), "{printed:?}");
    let stdout = text(&printed.stdout);
    assert!(
        stdout.contains(&format!(
            "claude mcp add --scope user taskvoice -- {} mcp\n",
            exe.display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("mcp__taskvoice__list_todos"), "{stdout}");
    assert!(stdout.ends_with('\n'));
    assert!(!log.exists());

    let applied = install(&env, &path, &["claude", "--apply"]);
    assert!(applied.status.success(), "{applied:?}");
    assert!(text(&applied.stdout).contains("Registered taskvoice's MCP server with Claude Code"));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!(
            "claude mcp add --scope user taskvoice -- {} mcp\n",
            exe.display()
        )
    );

    // Once Claude Code lists the server, running it again changes nothing.
    fs::write(
        home.join(".claude.json"),
        json!({"mcpServers": {"tv": {"command": exe, "args": ["mcp"]}}}).to_string(),
    )
    .unwrap();
    let again = install(&env, &path, &["claude", "--apply"]);
    assert!(again.status.success(), "{again:?}");
    assert!(text(&again.stdout).contains("already runs taskvoice's MCP server (`tv`"));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);

    // A different server under the name `taskvoice` is never replaced.
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::write(
        home.join(".gemini/settings.json"),
        r#"{"mcpServers": {"taskvoice": {"command": "/opt/other/server"}}}"#,
    )
    .unwrap();
    let refused = install(&env, &path, &["gemini", "--apply"]);
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("different MCP server named `taskvoice`"),
        "{refused:?}"
    );
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);

    // The agent's own failure is reported; a missing agent names the command to run.
    let failed = install(&env, &path, &["codex", "--apply"]);
    assert!(!failed.status.success());
    assert!(text(&failed.stderr).contains("failed"), "{failed:?}");
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .contains("codex mcp add taskvoice -- ")
    );
    let missing = install(&env, "/usr/bin:/bin", &["agy", "--apply"]);
    assert!(!missing.status.success());
    assert!(
        text(&missing.stderr).contains("could not run `agy`")
            && text(&missing.stderr).contains("agy mcp add taskvoice "),
        "{missing:?}"
    );
}

#[test]
fn json_settings_get_one_entry_with_a_backup_and_repeating_changes_nothing() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let home = env._tmp.path();
    let settings = home.join(".cursor/mcp.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = "{\n  // mine\n  \"mcpServers\": {\"other\": {\"command\": \"x\"}}\n}\n";
    fs::write(&settings, original).unwrap();

    let printed = install(&env, "/usr/bin:/bin", &["cursor"]);
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);

    let applied = install(&env, "/usr/bin:/bin", &["cursor", "--apply"]);
    assert!(applied.status.success(), "{applied:?}");
    assert!(text(&applied.stdout).ends_with(".\n\n") || text(&applied.stdout).ends_with('\n'));
    let after = fs::read_to_string(&settings).unwrap();
    assert!(after.contains("// mine"), "{after}");
    assert!(after.contains("\"taskvoice\": {"), "{after}");
    assert_eq!(
        fs::read_to_string(home.join(".cursor/mcp.json.taskvoice.bak")).unwrap(),
        original
    );
    let again = install(&env, "/usr/bin:/bin", &["cursor", "--apply"]);
    assert!(again.status.success(), "{again:?}");
    assert!(text(&again.stdout).contains("nothing changed"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), after);

    // Targets that only print refuse --apply, and --shell belongs to `install shell`.
    for (args, expected) in [
        (&["zed", "--apply"][..], "only prints"),
        (&["tmux", "--apply"][..], "only prints"),
        (&["kitty", "--shell", "zsh"][..], "`--shell` only applies"),
    ] {
        let out = install(&env, "/usr/bin:/bin", args);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out.stderr).contains(expected), "{args:?}: {out:?}");
    }
}

/// How each shell is started so that its hook runs after a `cd`: zsh calls `chpwd` hooks in a
/// script, bash runs `PROMPT_COMMAND` only when interactive, and fish's `--on-variable PWD`
/// functions and nushell's `env_change` hooks also need an interactive shell.
fn run_shell(
    shell: &str,
    snippet: &Path,
    start: &Path,
    target: &Path,
    env: &[(&str, &Path)],
) -> Option<Output> {
    let found = Command::new("sh")
        .args(["-c", &format!("command -v {shell}")])
        .output()
        .ok()?;
    if !found.status.success() {
        return None;
    }
    let (args, input): (Vec<String>, String) = match shell {
        "zsh" => (
            vec![
                "-f".into(),
                "-c".into(),
                format!(". '{}'; cd '{}'", snippet.display(), target.display()),
            ],
            String::new(),
        ),
        "bash" => (
            vec!["--norc".into(), "--noprofile".into(), "-i".into()],
            format!(
                ". '{}'\ncd '{}'\n:\nexit\n",
                snippet.display(),
                target.display()
            ),
        ),
        "fish" => (
            vec!["--no-config".into(), "-i".into()],
            format!(
                "source '{}'\ncd '{}'\nexit\n",
                snippet.display(),
                target.display()
            ),
        ),
        _ => (
            vec!["--no-config-file".into(), "-i".into()],
            format!(
                "source '{}'\ncd '{}'\nexit\n",
                snippet.display(),
                target.display()
            ),
        ),
    };
    let mut cmd = Command::new(shell);
    cmd.args(&args).current_dir(start).env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
    for (key, value) in env {
        cmd.env(key, value);
    }
    git::isolate(&mut cmd);
    use std::io::Write;
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    Some(child.wait_with_output().unwrap())
}

/// The hook of `install shell --shell SHELL` writes `last_repo` where taskvoice looks for it,
/// in each shell installed here; the MCP server outside any repository then uses that repository.
#[test]
fn shell_hooks_record_the_repository_where_taskvoice_reads_it() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let root = env._tmp.path();
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let repo = fs::canonicalize(&env.repo).unwrap();
    let mut ran = Vec::new();
    for shell in ["zsh", "bash", "fish", "nu"] {
        let out = install(&env, "/usr/bin:/bin", &["shell", "--shell", shell]);
        assert!(out.status.success(), "{out:?}");
        let snippet = root.join(format!("hook.{shell}"));
        fs::write(&snippet, &out.stdout).unwrap();
        // The default location under the home folder, then $XDG_STATE_HOME, then the override.
        let home = root.join(format!("home-{shell}"));
        let xdg = root.join(format!("xdg-{shell}"));
        let explicit = root.join(format!("explicit-{shell}"));
        let cases: [(Vec<(&str, &Path)>, PathBuf); 3] = [
            (
                vec![("HOME", &home)],
                home.join(".local/state/taskvoice/last_repo"),
            ),
            (
                vec![("HOME", &home), ("XDG_STATE_HOME", &xdg)],
                xdg.join("taskvoice/last_repo"),
            ),
            (
                vec![
                    ("HOME", &home),
                    ("XDG_STATE_HOME", &xdg),
                    ("TASKVOICE_STATE_DIR", &explicit),
                ],
                explicit.join("last_repo"),
            ),
        ];
        let mut skipped = false;
        for (vars, expected) in cases {
            let _ = fs::remove_file(&expected);
            let Some(output) = run_shell(shell, &snippet, &outside, &repo, &vars) else {
                skipped = true;
                break;
            };
            let written = fs::read_to_string(&expected)
                .unwrap_or_else(|_| panic!("{shell} wrote no {}: {output:?}", expected.display()));
            assert_eq!(written, format!("{}\n", repo.display()), "{shell}");
            assert_eq!(
                fs::metadata(&expected).unwrap().permissions().mode() & 0o077,
                0,
                "{shell}: last_repo is private"
            );
        }
        if !skipped {
            ran.push(shell);
        }
    }
    let _ = writeln_stderr(&format!("shell hooks run in: {ran:?}"));
    assert!(
        ran.contains(&"zsh") || ran.contains(&"bash"),
        "no shell ran: {ran:?}"
    );

    // taskvoice itself, outside any repository, finds the repository the hook recorded.
    if !task_installed() {
        return;
    }
    let home = root.join(format!("home-{}", ran[0]));
    let mut command = env.cmd();
    command
        .current_dir(&outside)
        .env_remove("TASKVOICE_STATE_DIR")
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &home)
        .arg("mcp");
    let results = mcp_calls(command, "2025-11-25", &[("get_project_context", json!({}))]);
    let (context, is_error): &(Value, bool) = &results[0];
    assert!(!is_error, "{context}");
    assert_eq!(context["scope"]["source"], "last_repository", "{context}");
}

fn writeln_stderr(line: &str) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(std::io::stderr(), "{line}")
}

#[test]
fn skill_target_prints_and_installs_with_destinations_backups_and_validation() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let home = env._tmp.path();
    let expected_skill = include_str!("../skills/taskvoice/SKILL.md");

    // Without --apply: prints the exact raw SKILL.md and writes nothing.
    let printed = install(&env, "/usr/bin:/bin", &["skill"]);
    assert!(printed.status.success(), "{printed:?}");
    assert!(printed.stderr.is_empty(), "{printed:?}");
    assert_eq!(text(&printed.stdout), expected_skill);
    assert!(!home.join(".agents/skills/taskvoice/SKILL.md").exists());

    // Default --apply installs to ~/.agents/skills/taskvoice/SKILL.md without a backup.
    let default_path = home.join(".agents/skills/taskvoice/SKILL.md");
    let applied = install(&env, "/usr/bin:/bin", &["skill", "--apply"]);
    assert!(applied.status.success(), "{applied:?}");
    assert!(
        text(&applied.stdout).contains("✓ Installed taskvoice skill to "),
        "{applied:?}"
    );
    assert_eq!(fs::read_to_string(&default_path).unwrap(), expected_skill);
    assert!(
        !home
            .join(".agents/skills/taskvoice/SKILL.md.taskvoice.bak")
            .exists()
    );

    // Repeating --apply is a no-op.
    let again = install(&env, "/usr/bin:/bin", &["skill", "--apply"]);
    assert!(again.status.success(), "{again:?}");
    assert!(
        text(&again.stdout).contains("already up to date"),
        "{again:?}"
    );
    assert!(
        !home
            .join(".agents/skills/taskvoice/SKILL.md.taskvoice.bak")
            .exists()
    );

    // Modifying the file and re-applying backs up the previous content privately.
    fs::write(&default_path, "# local override\n").unwrap();
    let updated = install(&env, "/usr/bin:/bin", &["skill", "--apply"]);
    assert!(updated.status.success(), "{updated:?}");
    assert!(
        text(&updated.stdout).contains("the previous version is in "),
        "{updated:?}"
    );
    assert_eq!(fs::read_to_string(&default_path).unwrap(), expected_skill);
    let backup = home.join(".agents/skills/taskvoice/SKILL.md.taskvoice.bak");
    assert_eq!(fs::read_to_string(&backup).unwrap(), "# local override\n");
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Built-in `--to` destinations.
    for (dest, expected_path) in [
        (
            "project",
            env.repo.join(".agents/skills/taskvoice/SKILL.md"),
        ),
        ("claude", home.join(".claude/skills/taskvoice/SKILL.md")),
        ("gemini", home.join(".gemini/skills/taskvoice/SKILL.md")),
        ("agy", home.join(".gemini/config/skills/taskvoice/SKILL.md")),
        ("cursor", home.join(".cursor/skills/taskvoice/SKILL.md")),
    ] {
        let out = install(&env, "/usr/bin:/bin", &["skill", "--apply", "--to", dest]);
        assert!(out.status.success(), "{dest}: {out:?}");
        assert_eq!(
            fs::read_to_string(&expected_path).unwrap(),
            expected_skill,
            "{dest}"
        );
    }

    // CODEX_HOME and COPILOT_HOME overrides are honored.
    let codex_home = home.join("custom-codex");
    let codex_out = env
        .cmd()
        .env("PATH", "/usr/bin:/bin")
        .env("CODEX_HOME", &codex_home)
        .args(["install", "skill", "--apply", "--to", "codex"])
        .output()
        .unwrap();
    assert!(codex_out.status.success(), "{codex_out:?}");
    assert_eq!(
        fs::read_to_string(codex_home.join("skills/taskvoice/SKILL.md")).unwrap(),
        expected_skill
    );

    let copilot_home = home.join("custom-copilot");
    let vscode_out = env
        .cmd()
        .env("PATH", "/usr/bin:/bin")
        .env("COPILOT_HOME", &copilot_home)
        .args(["install", "skill", "--apply", "--to", "vscode"])
        .output()
        .unwrap();
    assert!(vscode_out.status.success(), "{vscode_out:?}");
    assert_eq!(
        fs::read_to_string(copilot_home.join("skills/taskvoice/SKILL.md")).unwrap(),
        expected_skill
    );

    // Custom `--dir` installs to <DIR>/taskvoice/SKILL.md.
    let custom_dir = home.join("custom-skills");
    let custom_out = install(
        &env,
        "/usr/bin:/bin",
        &["skill", "--apply", "--dir", custom_dir.to_str().unwrap()],
    );
    assert!(custom_out.status.success(), "{custom_out:?}");
    assert_eq!(
        fs::read_to_string(custom_dir.join("taskvoice/SKILL.md")).unwrap(),
        expected_skill
    );

    // Invalid flag combinations exit with usage code 2.
    let custom_str = custom_dir.to_str().unwrap();
    for (args, expected_err) in [
        (vec!["skill", "--to", "claude"], "`--to` only applies"),
        (
            vec!["claude", "--apply", "--to", "claude"],
            "`--to` only applies",
        ),
        (vec!["skill", "--dir", custom_str], "`--dir` only applies"),
        (
            vec!["claude", "--apply", "--dir", custom_str],
            "`--dir` only applies",
        ),
        (
            vec!["skill", "--apply", "--to", "claude", "--dir", custom_str],
            "cannot be used with",
        ),
    ] {
        let out = install(&env, "/usr/bin:/bin", &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(
            text(&out.stderr).contains(expected_err),
            "{args:?}: {out:?}"
        );
    }
}
