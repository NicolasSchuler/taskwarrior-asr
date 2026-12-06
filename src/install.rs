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

pub const SHELL_SNIPPET: &str = r#"# taskvoice shell helpers (zsh / bash)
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
  # Optional gentle reminder at most once per hour when entering a repo:
  # taskvoice status --oneline --cooldown 60m
}
# zsh:
#   autoload -Uz add-zsh-hook && add-zsh-hook chpwd _taskvoice_track_repo
# bash:
#   PROMPT_COMMAND="_taskvoice_track_repo;${PROMPT_COMMAND:-}"
"#;

pub const HOTKEY_SNIPPET: &str = r#"# Global OS hotkey examples calling `taskvoice toggle` (press once to record, press again to save)

# macOS (skhd — ~/.skhdrc):
cmd + shift - v : ~/.cargo/bin/taskvoice toggle

# macOS (Hammerspoon — ~/.hammerspoon/init.lua):
-- GUI apps on macOS often omit ~/.cargo/bin from PATH; use the absolute binary path.
hs.hotkey.bind({"cmd", "shift"}, "v", function()
  hs.task.new(os.getenv("HOME") .. "/.cargo/bin/taskvoice", nil, {"toggle"}):start()
end)

# Linux (Hyprland — ~/.config/hypr/hyprland.conf):
bind = SUPER SHIFT, V, exec, taskvoice toggle

# Linux (Sway / i3 — ~/.config/sway/config):
bindsym $mod+Shift+v exec taskvoice toggle
"#;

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

#[derive(Debug, Default)]
pub struct IntegrationStatus {
    pub kitty_conf_configured: bool,
    pub agy_mcp_configured: bool,
}

pub fn detect_integrations() -> IntegrationStatus {
    let kitty_conf_configured = kitty_conf_path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.contains("taskvoice --overlay"))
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

pub fn run_install(target: InstallTarget, apply: bool) -> anyhow::Result<String> {
    match target {
        InstallTarget::Kitty => install_kitty(apply),
        InstallTarget::Shell => Ok(SHELL_SNIPPET.to_string()),
        InstallTarget::Hotkey => Ok(HOTKEY_SNIPPET.to_string()),
        InstallTarget::Agy => install_agy(apply),
    }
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

pub fn install_kitty_to_path(path: &Path) -> anyhow::Result<String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    if existing.contains("taskvoice --overlay") {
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
        assert!(hotkey.contains(".cargo/bin/taskvoice"));

        let agy = run_install(InstallTarget::Agy, false).unwrap();
        assert!(agy.contains("agy mcp add taskvoice taskvoice mcp"));
        assert!(agy.contains("mcp(taskvoice/get_project_context)"));
        assert!(agy.contains("mcp(taskvoice/list_todos)"));
        assert!(agy.contains("mcp(taskvoice/search_findings)"));
        assert!(agy.contains("mcp(taskvoice/list_projects_summary)"));
        assert_eq!(AGY_AGENTS_MD_SNIPPET.lines().count(), 4);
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
            after_first.matches("taskvoice --overlay --no-project\n").count(),
            1
        );

        let second = install_kitty_to_path(&conf).unwrap();
        assert!(second.contains("already present"));
        let after_second = fs::read_to_string(&conf).unwrap();
        assert_eq!(after_first, after_second);
    }
}
