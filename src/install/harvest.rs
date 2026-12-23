//! `taskvoice install claude-harvest` and `codex-harvest`: the session-end hook that runs
//! `taskvoice harvest`. Without `--apply` it is only printed; with it, the hook is added to
//! Claude Code's `~/.claude/settings.json` or Codex's `~/.codex/hooks.json` (`$CODEX_HOME`)
//! as text, keeping the rest of the file, after a backup next to it. A hook that already runs
//! `taskvoice harvest` is left alone.
//!
//! Format checked against the documentation on 2026-12-22: Claude Code
//! <https://code.claude.com/docs/en/hooks> (`SessionEnd`, shared budget of 1.5 s that a
//! per-hook `timeout` raises), Codex <https://learn.chatgpt.com/docs/hooks> (`SessionEnd`,
//! 1 s by default and at most 3, new hooks run only once trusted in `/hooks`).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::{Value, json};

use super::json_edit::{JsonInsert, insert_hook};
use super::{IntegrationPaths, shell_word};
use crate::config::display_path;
use crate::state::resolve_link;

/// Seconds the agent gives the hook; `harvest` itself returns at once.
const HOOK_TIMEOUT_SECS: u64 = 3;

/// The agent whose hook is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookAgent {
    Claude,
    Codex,
}

impl HookAgent {
    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The file `--apply` edits.
    fn settings_path(self, paths: &IntegrationPaths) -> Option<PathBuf> {
        match self {
            Self::Claude => paths
                .home
                .as_ref()
                .map(|home| home.join(".claude/settings.json")),
            Self::Codex => paths
                .codex_home
                .clone()
                .or_else(|| paths.home.as_ref().map(|home| home.join(".codex")))
                .map(|dir| dir.join("hooks.json")),
        }
    }
}

/// The matcher group to add under `hooks.SessionEnd`.
fn hook_group(agent: HookAgent, exe: &str) -> Value {
    json!({"hooks": [{
        "type": "command",
        "command": format!("{} harvest --agent {}", shell_word(exe), agent.name()),
        "timeout": HOOK_TIMEOUT_SECS,
    }]})
}

/// Parse the first shell word of `command` (supporting POSIX `'...'` with `'\''` continuations,
/// `"..."` double-quoted paths, and unquoted tokens), returning `(word, remainder)`.
fn first_shell_word(command: &str) -> Option<(String, &str)> {
    let bytes = command.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == bytes.len() {
        return None;
    }
    let mut word = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b if b.is_ascii_whitespace() => break,
            b'\'' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                word.push_str(&command[start..i]);
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    let ch = command[i..].chars().next()?;
                    word.push(ch);
                    i += ch.len_utf8();
                }
                if i >= bytes.len() {
                    return None;
                }
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                let ch = command[i..].chars().next()?;
                word.push(ch);
                i += ch.len_utf8();
            }
            _ => {
                let ch = command[i..].chars().next()?;
                word.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Some((word, &command[i..]))
}

/// Whether a hook handler already runs `taskvoice harvest`.
fn runs_harvest(handler: &Value) -> bool {
    let Some(command) = handler.get("command").and_then(Value::as_str) else {
        return false;
    };
    let Some((program, rest)) = first_shell_word(command) else {
        return false;
    };
    Path::new(&program)
        .file_stem()
        .is_some_and(|stem| stem == "taskvoice")
        && rest.split_whitespace().next() == Some("harvest")
}

/// The text of `taskvoice install AGENT-harvest`, after adding the hook with `apply`.
pub(crate) fn install(
    agent: HookAgent,
    apply: bool,
    paths: &IntegrationPaths,
    exe: &Path,
) -> anyhow::Result<String> {
    let exe = exe.to_string_lossy();
    let group = hook_group(agent, &exe);
    let path = agent
        .settings_path(paths)
        .context("no home folder to find the agent's settings in")?;
    let mut out = if apply {
        add_hook(agent, &path, &group)?
    } else {
        format!(
            "# {} runs this when a session ends. Merge into {}\n# (or run this again with --apply):\n{}\n",
            agent.label(),
            display_path(&path),
            serde_json::to_string_pretty(&json!({"hooks": {"SessionEnd": [group]}}))
                .unwrap_or_default()
        )
    };
    if agent == HookAgent::Codex {
        out.push_str(
            "\n# Codex runs a new or changed hook only after you review and trust it: open /hooks in Codex.\n",
        );
    }
    out.push_str(
        "\n# Nothing is read or sent until you allow it in your own config. It then sends the end of\n# each session (your and the agent's messages, no tool output) to your language model:\ntaskvoice config set agents.harvest_sessions true\n\n# What it proposes waits for Review in the inbox:\ntaskvoice inbox\n",
    );
    Ok(out)
}

/// Add `group` to the session-end hooks in the file at `path`, after a backup.
fn add_hook(agent: HookAgent, path: &Path, group: &Value) -> anyhow::Result<String> {
    let target =
        resolve_link(path).with_context(|| format!("could not write {}", display_path(path)))?;
    let text = match fs::read_to_string(&target) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(anyhow::Error::from(err).context(format!(
                "could not read {}; nothing changed",
                display_path(path)
            )));
        }
    };
    let result = insert_hook(&text, "SessionEnd", group, runs_harvest).map_err(|problem| {
        anyhow::anyhow!(
            "{} is not JSON taskvoice can add a hook to ({problem}); nothing changed. Add the hook `taskvoice install {}-harvest` prints by hand",
            display_path(path),
            agent.name()
        )
    })?;
    let updated = match result {
        JsonInsert::AlreadyPresent(_) => {
            return Ok(format!(
                "✓ {} already runs `taskvoice harvest` when a session ends ({}); nothing changed.\n",
                agent.label(),
                display_path(path)
            ));
        }
        JsonInsert::NameTaken => unreachable!("hooks have no names"),
        JsonInsert::Inserted(updated) => updated,
    };
    let mut backup_note = String::new();
    if !text.is_empty() {
        let backup = super::agents::backup_path(&target);
        // Owner-only from the start: settings files can hold other keys.
        crate::state::write_private_file_atomic(&backup, text.as_bytes(), true).with_context(
            || format!("could not back up {}; nothing changed", display_path(path)),
        )?;
        backup_note = format!(" (the previous version is in {})", display_path(&backup));
    }
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", display_path(dir)))?;
    }
    crate::state::write_file_atomic_preserving_mode(&target, updated.as_bytes(), false)
        .with_context(|| format!("could not write {}", display_path(path)))?;
    Ok(format!(
        "✓ Added the session-end hook to {}{backup_note}. It runs from the next {} session.\n",
        display_path(path),
        agent.label()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> IntegrationPaths {
        IntegrationPaths {
            home: Some(root.join("home")),
            app_config: None,
            xdg_config: None,
            codex_home: None,
            copilot_home: None,
            kitty_conf: None,
        }
    }

    #[test]
    fn the_hook_is_printed_without_apply_and_added_once_with_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let exe = Path::new("/opt/my tools/taskvoice");
        let settings = tmp.path().join("home/.claude/settings.json");

        let printed = install(HookAgent::Claude, false, &p, exe).unwrap();
        assert!(
            printed.contains("\"command\": \"'/opt/my tools/taskvoice' harvest --agent claude\""),
            "{printed}"
        );
        assert!(
            printed.contains("agents.harvest_sessions true"),
            "{printed}"
        );
        assert!(!settings.exists(), "printing changes nothing");

        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, "{\n  \"model\": \"opus\"\n}\n").unwrap();
        let applied = install(HookAgent::Claude, true, &p, exe).unwrap();
        assert!(
            applied.contains("✓ Added the session-end hook"),
            "{applied}"
        );
        let written: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(written["model"], "opus");
        assert!(runs_harvest(&written["hooks"]["SessionEnd"][0]["hooks"][0]));
        let backup = super::super::agents::backup_path(&settings);
        assert_eq!(
            fs::read_to_string(backup).unwrap(),
            "{\n  \"model\": \"opus\"\n}\n"
        );

        let again = install(HookAgent::Claude, true, &p, exe).unwrap();
        assert!(
            again.contains("already runs `taskvoice harvest`"),
            "{again}"
        );
        let groups = serde_json::from_str::<Value>(&fs::read_to_string(&settings).unwrap())
            .unwrap()["hooks"]["SessionEnd"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(groups, 1);
    }

    #[test]
    fn codex_gets_its_hooks_file_under_codex_home_and_the_trust_note() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = IntegrationPaths {
            codex_home: Some(tmp.path().join("codex")),
            ..paths(tmp.path())
        };
        let applied = install(HookAgent::Codex, true, &p, Path::new("taskvoice")).unwrap();
        assert!(applied.contains("/hooks in Codex"), "{applied}");
        let written: Value =
            serde_json::from_str(&fs::read_to_string(tmp.path().join("codex/hooks.json")).unwrap())
                .unwrap();
        assert_eq!(
            written["hooks"]["SessionEnd"][0]["hooks"][0]["command"],
            "taskvoice harvest --agent codex"
        );

        // A file it cannot edit is left as it was.
        let broken = tmp.path().join("codex/hooks.json");
        fs::write(&broken, "{\"hooks\": []}").unwrap();
        let other = IntegrationPaths {
            codex_home: Some(tmp.path().join("codex")),
            ..paths(tmp.path())
        };
        let err = install(HookAgent::Codex, true, &other, Path::new("taskvoice")).unwrap_err();
        assert!(err.to_string().contains("nothing changed"), "{err}");
        assert_eq!(fs::read_to_string(&broken).unwrap(), "{\"hooks\": []}");
    }

    #[test]
    fn runs_harvest_matches_apostrophe_quoted_binary_paths_idempotently() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let exe = Path::new("/Users/Jo O'Neil/bin/taskvoice");
        let settings = tmp.path().join("home/.claude/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, "{}\n").unwrap();

        let first = install(HookAgent::Claude, true, &p, exe).unwrap();
        assert!(first.contains("✓ Added"), "{first}");
        let second = install(HookAgent::Claude, true, &p, exe).unwrap();
        assert!(
            second.contains("already runs `taskvoice harvest`"),
            "{second}"
        );
    }
}
