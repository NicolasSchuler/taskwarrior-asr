//! `taskvoice install`: snippets that connect taskvoice to Kitty, the shell, global hotkey
//! daemons and the Antigravity (`agy`) MCP client, and the detection `doctor` uses to report
//! which of them are set up.
//!
//! Only two targets change anything, and only with `--apply`: `kitty` appends
//! [`KITTY_SNIPPET`] to `kitty.conf` (once; it is skipped when the file already binds
//! `taskvoice --overlay`), and `agy` runs `agy mcp add`. `shell` and `hotkey` only print text.
//! The shell snippet's state-directory lookup (`TASKVOICE_STATE_DIR`, then
//! `$XDG_STATE_HOME/taskvoice`, then `~/.local/state/taskvoice`) must stay in step with
//! [`crate::config::state_dir`], since it writes the `last_repo` file that project detection
//! falls back to outside a Git repository (see [`crate::context`]).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cli::InstallTarget;
use crate::config::home_dir;

pub const KITTY_SNIPPET: &str = "\
# taskvoice overlays (fast voice capture, global capture without repo project, & conversational recall)
map ctrl+shift+v launch --type=overlay --cwd=current taskvoice --overlay
map ctrl+shift+alt+v launch --type=overlay --cwd=current taskvoice --overlay --no-project
map ctrl+shift+a launch --type=overlay --cwd=current taskvoice ask --overlay
";

pub const SHELL_SNIPPET: &str = r#"# taskvoice shell helpers (zsh / bash): paste into ~/.zshrc or ~/.bashrc, then register
# the repo-tracking hook as described at the end.
alias tv='taskvoice'
alias tvt='taskvoice text'
alias tvd='taskvoice today'
alias tvn='taskvoice note'
alias tva='taskvoice ask'
alias tvf='taskvoice findings'
alias tvu='taskvoice undo'

# Keep ~/.local/state/taskvoice/last_repo updated as you cd across Git repos
# (used by global OS hotkeys running `taskvoice toggle` outside a terminal).
_taskvoice_track_repo() {
  local root state_dir tmp_file
  root=$(git rev-parse --show-toplevel 2>/dev/null) || return 0
  state_dir="${TASKVOICE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/taskvoice}"
  (
    umask 077
    mkdir -p "$state_dir"
    tmp_file="$state_dir/.last_repo.tmp.$$"
    printf '%s\n' "$root" > "$tmp_file" && mv -f "$tmp_file" "$state_dir/last_repo"
  )
  # Optional gentle reminder at most once per hour when entering a repo (uncomment to enable):
  # taskvoice status --oneline --cooldown 60m
}
# The hook is defined above but not yet registered. To register it, uncomment the line
# for your shell below (delete the leading `#   `), or append that line to your rc file:
# zsh (~/.zshrc):
#   autoload -Uz add-zsh-hook && add-zsh-hook chpwd _taskvoice_track_repo
# bash (~/.bashrc):
#   PROMPT_COMMAND="_taskvoice_track_repo;${PROMPT_COMMAND:-}"
"#;

/// Platforms with hotkey examples in `taskvoice install hotkey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyPlatform {
    /// skhd and Hammerspoon.
    MacOs,
    /// Hyprland and Sway / i3.
    Linux,
    /// Any other system: every example.
    Other,
}

impl HotkeyPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }
}

/// `path` as one word for `sh`: unchanged when it holds only safe characters, else single-quoted.
fn shell_word(path: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c);
    if !path.is_empty() && path.chars().all(safe) {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// `path` as a Lua string literal.
fn lua_string(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The `install hotkey` text for `platform`, calling the taskvoice binary at `exe` by its
/// absolute path: hotkey daemons start commands with a minimal `PATH` that usually lacks the
/// directory taskvoice was installed to.
pub fn hotkey_snippet(platform: HotkeyPlatform, exe: &Path) -> String {
    let exe = exe.display().to_string();
    let sh = shell_word(&exe);
    let mut out = String::from(
        "# Global OS hotkey calling `taskvoice toggle` (press once to record, press again to save)\n",
    );
    let macos = format!(
        "\n# macOS (skhd — ~/.skhdrc):\n\
         cmd + shift - v : {sh} toggle\n\
         \n# macOS (Hammerspoon — ~/.hammerspoon/init.lua):\n\
         hs.hotkey.bind({{\"cmd\", \"shift\"}}, \"v\", function()\n\
         \x20 hs.task.new({}, nil, {{\"toggle\"}}):start()\n\
         end)\n",
        lua_string(&exe)
    );
    let linux = format!(
        "\n# Linux (Hyprland — ~/.config/hypr/hyprland.conf):\n\
         bind = SUPER SHIFT, V, exec, {sh} toggle\n\
         \n# Linux (Sway / i3 — ~/.config/sway/config):\n\
         bindsym $mod+Shift+v exec {sh} toggle\n"
    );
    match platform {
        HotkeyPlatform::MacOs => {
            out.push_str("# Showing the macOS examples (detected platform).\n");
            out.push_str(&macos);
        }
        HotkeyPlatform::Linux => {
            out.push_str("# Showing the Linux examples (detected platform).\n");
            out.push_str(&linux);
        }
        HotkeyPlatform::Other => {
            out.push_str("# Showing the examples for every supported platform.\n");
            out.push_str(&macos);
            out.push_str(&linux);
        }
    }
    out.push_str(&format!(
        "\n# Notes:\n\
         # - Hotkey daemons do not read your shell's rc files. An API key referenced through\n\
         #   `api_key_env` must be set in the daemon's own environment, or the capture fails.\n\
         # - Set `TASKVOICE_TASK_BIN` (in that environment) to pin the Taskwarrior binary; otherwise\n\
         #   taskvoice looks for `task` on PATH, then in {}.\n\
         # - Failed hotkey captures are kept for `taskvoice retry`; `taskvoice doctor` shows the\n\
         #   last error the hotkey worker logged.\n",
        crate::taskwarrior::FALLBACK_TASK_DIRS.join(", ")
    ));
    out
}

/// Optional read-only MCP tool allowlist for Antigravity CLI (`settings.json`).
/// `list_meetings` and `get_meeting` are intentionally omitted so meeting summaries and full
/// transcripts still require user approval.
pub const AGY_ALLOWLIST_SNIPPET: &str = r#"{
  "permissions": {
    "allow": [
      "mcp(taskvoice/get_project_context)",
      "mcp(taskvoice/list_todos)",
      "mcp(taskvoice/search_findings)",
      "mcp(taskvoice/list_projects_summary)"
    ]
  }
}"#;

pub const AGY_AGENTS_MD_SNIPPET: &str = "\
- When the user mentions TODOs, deadlines, project progress, or past experimental results, call `taskvoice` MCP tools (`get_project_context`, `list_todos`, `search_findings`) before proposing work.
- Check `search_findings` before re-running experiments or ablations so past dead ends are not repeated.
- When finishing a tracked task or discovering a reusable dead end, offer to update Taskwarrior via `complete_todo` or `log_finding`.
- Prefer `taskvoice` project context over guessing open tasks from commit history.";

/// Which integrations are set up, judged from their config files: `kitty.conf` mentions
/// `taskvoice --overlay`, and `~/.gemini/config/mcp_config.json` mentions `"taskvoice"`.
#[derive(Debug, Default)]
pub struct IntegrationStatus {
    pub kitty_conf_configured: bool,
    pub agy_mcp_configured: bool,
}

fn has_kitty_overlay_binding(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with('#') && trimmed.contains("taskvoice --overlay")
    })
}

pub fn detect_integrations() -> IntegrationStatus {
    let kitty_conf_configured = kitty_conf_path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| has_kitty_overlay_binding(&s))
        .unwrap_or(false);

    let agy_mcp_configured = home_dir()
        .ok()
        .map(|h| h.join(".gemini/config/mcp_config.json"))
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.contains("\"taskvoice\""))
        .unwrap_or(false);

    IntegrationStatus {
        kitty_conf_configured,
        agy_mcp_configured,
    }
}

pub use crate::cli::print_only_note;

pub fn run_install(target: InstallTarget, apply: bool) -> anyhow::Result<String> {
    match target {
        InstallTarget::Kitty => install_kitty(apply),
        InstallTarget::Shell => Ok(SHELL_SNIPPET.to_string()),
        InstallTarget::Hotkey => Ok(hotkey_snippet(HotkeyPlatform::current(), &taskvoice_exe())),
        InstallTarget::Agy => install_agy(apply),
    }
}

/// Absolute path of the running taskvoice binary, or the bare name when it cannot be found.
fn taskvoice_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("taskvoice"))
}

pub fn install_kitty(apply: bool) -> anyhow::Result<String> {
    if !apply {
        return Ok(format!(
            "# Add to ~/.config/kitty/kitty.conf (or run `taskvoice install kitty --apply`):\n\n{KITTY_SNIPPET}"
        ));
    }
    let path = kitty_conf_path()?;
    install_kitty_to_path(&path)
}

/// Append [`KITTY_SNIPPET`] to the `kitty.conf` at `path` unless it already binds
/// `taskvoice --overlay`.
pub fn install_kitty_to_path(path: &Path) -> anyhow::Result<String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A missing file is simply empty; any other read error must stop us from appending blindly.
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(anyhow::Error::from(e).context(format!(
                "could not read {}; nothing was appended",
                path.display()
            )));
        }
    };
    if has_kitty_overlay_binding(&existing) {
        return Ok(format!(
            "✓ Kitty overlay binding already present in {}",
            path.display()
        ));
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(file)?;
    }
    writeln!(file, "\n{KITTY_SNIPPET}")?;
    Ok(format!(
        "✓ Appended Kitty overlay bindings to {}\n  Reload Kitty config with Ctrl+Shift+F5.",
        path.display()
    ))
}

fn kitty_conf_path() -> anyhow::Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("kitty/kitty.conf"));
    }
    Ok(home_dir()?.join(".config/kitty/kitty.conf"))
}

pub fn install_agy(apply: bool) -> anyhow::Result<String> {
    let mut out = String::new();

    if apply {
        let status = Command::new("agy")
            .args(["mcp", "add", "taskvoice", "taskvoice", "mcp"])
            .status();
        match status {
            Ok(s) if s.success() => {
                out.push_str("✓ Registered `taskvoice` MCP server via `agy mcp add taskvoice taskvoice mcp`.\n\n");
            }
            Ok(s) => {
                anyhow::bail!("`agy mcp add taskvoice taskvoice mcp` exited with status {s}");
            }
            Err(e) => {
                anyhow::bail!(
                    "could not execute `agy` ({e}). Ensure Antigravity CLI is on your PATH, or run:\n  agy mcp add taskvoice taskvoice mcp"
                );
            }
        }
    } else {
        out.push_str("# 1. Register stdio MCP server in ~/.gemini/config/mcp_config.json\n");
        out.push_str("#    (run directly with `taskvoice install agy --apply`):\n");
        out.push_str("agy mcp add taskvoice taskvoice mcp\n\n");
    }

    out.push_str("# 2. Optional: allow read-only calls without prompts in ~/.gemini/antigravity-cli/settings.json:\n");
    out.push_str(AGY_ALLOWLIST_SNIPPET);
    out.push_str("\n\n");
    out.push_str("# 3. Optional 4-line AGENTS.md snippet:\n");
    out.push_str(AGY_AGENTS_MD_SNIPPET);
    out.push('\n');

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_snippets_contain_expected_commands() {
        let kitty = run_install(InstallTarget::Kitty, false).unwrap();
        assert!(kitty.contains("launch --type=overlay --cwd=current taskvoice --overlay"));
        assert!(
            kitty.contains("launch --type=overlay --cwd=current taskvoice --overlay --no-project")
        );
        assert!(kitty.contains("taskvoice ask --overlay"));

        let shell = run_install(InstallTarget::Shell, false).unwrap();
        assert!(shell.contains("TASKVOICE_STATE_DIR"));
        assert!(shell.contains("taskvoice status --oneline --cooldown 60m"));

        let hotkey = run_install(InstallTarget::Hotkey, false).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(
            hotkey.contains(&format!("{} toggle", exe.display())),
            "{hotkey}"
        );

        let agy = run_install(InstallTarget::Agy, false).unwrap();
        assert!(agy.contains("agy mcp add taskvoice taskvoice mcp"));
        assert!(agy.contains("mcp(taskvoice/get_project_context)"));
        assert!(agy.contains("mcp(taskvoice/list_todos)"));
        assert!(agy.contains("mcp(taskvoice/search_findings)"));
        assert!(agy.contains("mcp(taskvoice/list_projects_summary)"));
        assert_eq!(AGY_AGENTS_MD_SNIPPET.lines().count(), 4);
    }

    #[test]
    fn hotkey_snippet_shows_the_detected_platform_with_the_absolute_binary_path() {
        let exe = Path::new("/Users/me/.cargo/bin/taskvoice");
        let mac = hotkey_snippet(HotkeyPlatform::MacOs, exe);
        assert!(mac.contains("Showing the macOS examples"), "{mac}");
        assert!(
            mac.contains("cmd + shift - v : /Users/me/.cargo/bin/taskvoice toggle\n"),
            "{mac}"
        );
        assert!(
            mac.contains(
                r#"hs.task.new("/Users/me/.cargo/bin/taskvoice", nil, {"toggle"}):start()"#
            ),
            "{mac}"
        );
        assert!(
            !mac.contains("Hyprland") && !mac.contains("bindsym"),
            "{mac}"
        );

        let linux = hotkey_snippet(HotkeyPlatform::Linux, Path::new("/home/me/bin/taskvoice"));
        assert!(linux.contains("Showing the Linux examples"), "{linux}");
        assert!(
            linux.contains("bind = SUPER SHIFT, V, exec, /home/me/bin/taskvoice toggle\n"),
            "{linux}"
        );
        assert!(
            linux.contains("bindsym $mod+Shift+v exec /home/me/bin/taskvoice toggle\n"),
            "{linux}"
        );
        assert!(
            !linux.contains("skhd") && !linux.contains("hs.task"),
            "{linux}"
        );

        let all = hotkey_snippet(HotkeyPlatform::Other, exe);
        assert!(all.contains("skhd") && all.contains("Hyprland"), "{all}");

        // Both notes appear for every platform.
        for text in [&mac, &linux, &all] {
            assert!(text.contains("`api_key_env` must be set in the daemon's own environment"));
            assert!(text.contains("Set `TASKVOICE_TASK_BIN`"));
            assert!(text.contains("/opt/homebrew/bin, /usr/local/bin, /usr/bin"));
        }

        // A path with spaces or quotes stays one word for the shell and one Lua string.
        let odd = hotkey_snippet(
            HotkeyPlatform::Other,
            Path::new("/Users/Jo O'Neil/bin/taskvoice"),
        );
        assert!(
            odd.contains(r#"cmd + shift - v : '/Users/Jo O'\''Neil/bin/taskvoice' toggle"#),
            "{odd}"
        );
        assert!(
            odd.contains(r#"hs.task.new("/Users/Jo O'Neil/bin/taskvoice", nil"#),
            "{odd}"
        );
    }

    #[test]
    fn shell_snippet_says_how_to_register_the_hook() {
        let shell = run_install(InstallTarget::Shell, false).unwrap();
        assert!(
            shell.contains("paste into ~/.zshrc or ~/.bashrc, then register"),
            "{shell}"
        );
        assert!(
            shell.contains("uncomment the line\n# for your shell below"),
            "{shell}"
        );
        assert!(shell.contains("add-zsh-hook chpwd _taskvoice_track_repo"));
        assert!(shell.contains(r#"PROMPT_COMMAND="_taskvoice_track_repo;${PROMPT_COMMAND:-}""#));
    }

    #[test]
    fn kitty_binding_text_is_unchanged() {
        assert_eq!(
            run_install(InstallTarget::Kitty, false).unwrap(),
            "# Add to ~/.config/kitty/kitty.conf (or run `taskvoice install kitty --apply`):\n\n\
             # taskvoice overlays (fast voice capture, global capture without repo project, & conversational recall)\n\
             map ctrl+shift+v launch --type=overlay --cwd=current taskvoice --overlay\n\
             map ctrl+shift+alt+v launch --type=overlay --cwd=current taskvoice --overlay --no-project\n\
             map ctrl+shift+a launch --type=overlay --cwd=current taskvoice ask --overlay\n"
        );
    }

    #[test]
    fn install_kitty_apply_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conf = tmp.path().join("kitty/kitty.conf");
        fs::create_dir_all(conf.parent().unwrap()).unwrap();
        fs::write(&conf, "font_size 13.0").unwrap();

        let first = install_kitty_to_path(&conf).unwrap();
        assert!(first.contains("Appended"));
        let after_first = fs::read_to_string(&conf).unwrap();
        assert_eq!(after_first.matches("taskvoice --overlay\n").count(), 1);
        assert_eq!(
            after_first
                .matches("taskvoice --overlay --no-project\n")
                .count(),
            1
        );

        let second = install_kitty_to_path(&conf).unwrap();
        assert!(second.contains("already present"));
        let after_second = fs::read_to_string(&conf).unwrap();
        assert_eq!(after_first, after_second);
    }

    #[test]
    fn install_kitty_refuses_to_append_to_an_unreadable_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        // Not valid UTF-8, so it cannot be read as text (independent of file permissions).
        let original = b"font_size 13.0\n\xff\xfe broken\n".to_vec();
        fs::write(&conf, &original).unwrap();

        let err = install_kitty_to_path(&conf).unwrap_err();
        assert!(
            format!("{err:#}").contains("nothing was appended"),
            "{err:#}"
        );
        assert_eq!(fs::read(&conf).unwrap(), original);

        // A missing file is still created with the bindings.
        let fresh = tmp.path().join("new/kitty.conf");
        assert!(install_kitty_to_path(&fresh).unwrap().contains("Appended"));
        assert!(
            fs::read_to_string(&fresh)
                .unwrap()
                .contains("taskvoice --overlay")
        );
    }

    #[test]
    fn commented_kitty_binding_is_not_treated_as_configured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        fs::write(&conf, "# map f1 launch taskvoice --overlay\n").unwrap();
        assert!(!has_kitty_overlay_binding(
            &fs::read_to_string(&conf).unwrap()
        ));
        let msg = install_kitty_to_path(&conf).unwrap();
        assert!(msg.contains("Appended"));
        assert!(has_kitty_overlay_binding(
            &fs::read_to_string(&conf).unwrap()
        ));
    }
}
