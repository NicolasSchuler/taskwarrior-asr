//! `taskvoice install`: snippets that connect taskvoice to Kitty, the shell, global hotkey
//! daemons and the Antigravity (`agy`) MCP client, and the detection `doctor` uses to report
//! which of them are set up, including the coding agents whose configuration registers
//! taskvoice's MCP server ([`detect_integrations`]).
//!
//! Only two targets change anything, and only with `--apply`: `kitty` appends the mappings of
//! [`KITTY_SNIPPET`] whose keys are still free to `kitty.conf` (once; nothing is appended when the
//! file or one it includes already maps `taskvoice --overlay`, and a key the user mapped is left
//! alone and named), and `agy` runs `agy mcp add`. `shell` and `hotkey` only print text. Older
//! versions suggested Kitty's own paste and background-opacity keys; those mappings are pointed
//! out (by `doctor` and by `install kitty --apply`) but never rewritten.
//! The shell snippet's state-directory lookup (`TASKVOICE_STATE_DIR`, then
//! `$XDG_STATE_HOME/taskvoice`, then `~/.local/state/taskvoice`) must stay in step with
//! [`crate::config::state_dir`], since it writes the `last_repo` file that project detection
//! falls back to outside a Git repository (see [`crate::context`]).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;

use crate::cli::InstallTarget;
use crate::config::{display_path, home_dir};

mod kitty_conf;
pub(crate) use kitty_conf::{KittyMapping, read_mappings as read_kitty_mappings};

/// The overlay mappings `taskvoice install kitty` suggests, one `map` line per key.
pub const KITTY_SNIPPET: &str = "\
# taskvoice overlays: capture, capture without the repository's project, and ask
map ctrl+shift+d launch --type=overlay --cwd=current taskvoice --overlay
map ctrl+shift+alt+d launch --type=overlay --cwd=current taskvoice --overlay --no-project
map ctrl+shift+i launch --type=overlay --cwd=current taskvoice ask --overlay
";

const KITTY_HEADER: &str =
    "# taskvoice overlays: capture, capture without the repository's project, and ask";

/// One overlay mapping `install kitty` suggests.
struct KittyBinding {
    key: &'static str,
    command: &'static str,
}

impl KittyBinding {
    fn line(&self) -> String {
        format!(
            "map {} launch --type=overlay --cwd=current {}",
            self.key, self.command
        )
    }
}

/// Keys that Kitty's default configuration leaves free on macOS and Linux: of its `ctrl+shift`
/// letter shortcuts (see `kitty.conf(5)`), only d, i, m and y are unused, and of
/// `ctrl+shift+alt` only h and t are used.
const KITTY_BINDINGS: [KittyBinding; 3] = [
    KittyBinding {
        key: "ctrl+shift+d",
        command: "taskvoice --overlay",
    },
    KittyBinding {
        key: "ctrl+shift+alt+d",
        command: "taskvoice --overlay --no-project",
    },
    KittyBinding {
        key: "ctrl+shift+i",
        command: "taskvoice ask --overlay",
    },
];

/// The suggested Kitty keys, for prompts: `ctrl+shift+d / ctrl+shift+alt+d / ctrl+shift+i`.
pub fn kitty_keys() -> String {
    KITTY_BINDINGS
        .iter()
        .map(|binding| binding.key)
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Taskvoice overlay keys older versions suggested that take one of Kitty's own shortcuts, with
/// what the user lost and the key that replaces it.
const OLD_KITTY_KEYS: [(&str, &str, &str); 2] = [
    ("ctrl+shift+v", "Kitty's paste", "ctrl+shift+d"),
    (
        "ctrl+shift+a",
        "the start of Kitty's background-opacity keys",
        "ctrl+shift+i",
    ),
];

/// How to move taskvoice overlays off Kitty's own paste and background-opacity keys, one line per
/// mapping, or `None` when no mapping takes them. Nothing is changed: the user edits the lines.
pub(crate) fn old_kitty_key_advice(mappings: &[KittyMapping]) -> Option<String> {
    let lines: Vec<String> = mappings
        .iter()
        .filter(|mapping| mapping.taskvoice_overlay)
        .filter_map(|mapping| {
            let (key, lost, new) = OLD_KITTY_KEYS
                .iter()
                .find(|(key, ..)| *key == mapping.key)?;
            let new_taken = mappings.iter().any(|other| other.key == *new);
            let to = if new_taken {
                "a free key (see `taskvoice install kitty`)".to_string()
            } else {
                format!("`{new}`")
            };
            Some(format!(
                "{}:{} maps taskvoice to `{key}`, which is {lost}. To get it back, change `{key}` on that line to {to} and reload Kitty (ctrl+shift+f5)",
                display_path(&mapping.file),
                mapping.line
            ))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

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

/// Which integrations are set up, judged from their config files: `kitty.conf` (or a file it
/// includes) maps `taskvoice --overlay`, and a coding agent's MCP configuration registers a
/// server that runs `taskvoice` (see [`detect_integrations`]). Also whether this process runs
/// inside Kitty, and inside tmux there.
#[derive(Debug, Clone, Default)]
pub struct IntegrationStatus {
    pub kitty_conf_configured: bool,
    /// Antigravity (`agy`) is among [`IntegrationStatus::agents`].
    #[cfg_attr(not(test), expect(dead_code, reason = "read only by tests"))]
    pub agy_mcp_configured: bool,
    /// How to move overlay keys in the user's `kitty.conf` off Kitty's own paste and
    /// background-opacity keys, one line per mapping; `None` when no mapping takes them.
    pub kitty_key_advice: Option<String>,
    /// The coding agents whose configuration registers taskvoice's MCP server, in a fixed order
    /// (`Claude Code`, `Codex`, `Gemini CLI`, `Antigravity`, `Cursor`, `VS Code`,
    /// `Claude Desktop`).
    pub agents: Vec<&'static str>,
    pub in_kitty: bool,
    pub in_tmux: bool,
}

/// Where [`detect_integrations_in`] looks: the home folder, the folder desktop apps keep their
/// settings in (`~/Library/Application Support` on macOS, else `$XDG_CONFIG_HOME` or
/// `~/.config`), Codex's `CODEX_HOME` when set, and `kitty.conf`.
#[derive(Debug, Clone)]
pub(crate) struct IntegrationPaths {
    pub home: Option<PathBuf>,
    pub app_config: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub kitty_conf: Option<PathBuf>,
}

impl IntegrationPaths {
    fn from_env() -> Self {
        let home = home_dir().ok();
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let app_config = if cfg!(target_os = "macos") {
            home.as_ref()
                .map(|home| home.join("Library/Application Support"))
        } else {
            var("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")))
        };
        Self {
            app_config,
            codex_home: var("CODEX_HOME"),
            kitty_conf: kitty_conf_path().ok(),
            home,
        }
    }
}

/// How a coding agent's configuration file lists its MCP servers.
#[derive(Clone, Copy)]
enum McpConfigFormat {
    /// JSON with the servers under `mcpServers` (or `servers`, as VS Code has it).
    Json,
    /// Claude Code's `~/.claude.json`: `mcpServers` for every project, and
    /// `projects.<folder>.mcpServers` for one.
    ClaudeCode,
    /// Codex's TOML, with one `[mcp_servers.<name>]` table per server.
    CodexToml,
}

/// The folder an agent's configuration path is relative to.
#[derive(Clone, Copy)]
enum ConfigBase {
    Home,
    AppConfig,
    CodexHome,
}

/// The coding agents `doctor` recognizes, and where each keeps its MCP servers. A new agent is
/// one more entry.
const AGENT_CONFIGS: [(&str, ConfigBase, &str, McpConfigFormat); 7] = [
    (
        "Claude Code",
        ConfigBase::Home,
        ".claude.json",
        McpConfigFormat::ClaudeCode,
    ),
    (
        "Codex",
        ConfigBase::CodexHome,
        "config.toml",
        McpConfigFormat::CodexToml,
    ),
    (
        "Gemini CLI",
        ConfigBase::Home,
        ".gemini/settings.json",
        McpConfigFormat::Json,
    ),
    (
        AGY_AGENT,
        ConfigBase::Home,
        ".gemini/config/mcp_config.json",
        McpConfigFormat::Json,
    ),
    (
        "Cursor",
        ConfigBase::Home,
        ".cursor/mcp.json",
        McpConfigFormat::Json,
    ),
    (
        "VS Code",
        ConfigBase::AppConfig,
        "Code/User/mcp.json",
        McpConfigFormat::Json,
    ),
    (
        "Claude Desktop",
        ConfigBase::AppConfig,
        "Claude/claude_desktop_config.json",
        McpConfigFormat::Json,
    ),
];

const AGY_AGENT: &str = "Antigravity";

/// Whether an MCP server entry (`{"command": …}`) or its name is taskvoice.
fn is_taskvoice_server(name: &str, command: Option<&str>) -> bool {
    name == "taskvoice"
        || command
            .and_then(|command| Path::new(command.trim()).file_stem())
            .is_some_and(|stem| stem == "taskvoice")
}

fn json_servers_register_taskvoice(servers: Option<&serde_json::Value>) -> bool {
    servers
        .and_then(serde_json::Value::as_object)
        .is_some_and(|servers| {
            servers.iter().any(|(name, entry)| {
                is_taskvoice_server(name, entry.get("command").and_then(|c| c.as_str()))
            })
        })
}

/// Whether `text`, an agent's configuration in `format`, registers taskvoice's MCP server. Only
/// server entries count, so a note or an argument that mentions taskvoice does not.
fn registers_taskvoice(text: &str, format: McpConfigFormat) -> bool {
    match format {
        McpConfigFormat::Json | McpConfigFormat::ClaudeCode => {
            let Ok(config) = serde_json::from_str::<serde_json::Value>(text) else {
                return false;
            };
            let registered = |section: &serde_json::Value| {
                json_servers_register_taskvoice(section.get("mcpServers"))
                    || json_servers_register_taskvoice(section.get("servers"))
            };
            registered(&config)
                || (matches!(format, McpConfigFormat::ClaudeCode)
                    && config
                        .get("projects")
                        .and_then(serde_json::Value::as_object)
                        .is_some_and(|projects| projects.values().any(registered)))
        }
        McpConfigFormat::CodexToml => text.parse::<toml::Table>().is_ok_and(|config| {
            config
                .get("mcp_servers")
                .and_then(toml::Value::as_table)
                .is_some_and(|servers| {
                    servers.iter().any(|(name, entry)| {
                        is_taskvoice_server(name, entry.get("command").and_then(|c| c.as_str()))
                    })
                })
        }),
    }
}

/// [`IntegrationStatus`] for this user: reads `kitty.conf` and the coding agents' configuration
/// files, and the environment for Kitty and tmux. Nothing is changed.
pub fn detect_integrations() -> IntegrationStatus {
    IntegrationStatus {
        in_kitty: crate::kitty::is_kitty(),
        in_tmux: crate::kitty::is_tmux(),
        ..detect_integrations_in(&IntegrationPaths::from_env())
    }
}

/// The configuration-file part of [`detect_integrations`], reading only below `paths`.
pub(crate) fn detect_integrations_in(paths: &IntegrationPaths) -> IntegrationStatus {
    let kitty_mappings = paths
        .kitty_conf
        .as_deref()
        .and_then(|conf| read_kitty_mappings(conf).ok())
        .unwrap_or_default();
    let agents: Vec<&'static str> = AGENT_CONFIGS
        .iter()
        .filter(|(_, base, relative, format)| {
            let base = match base {
                ConfigBase::Home => paths.home.clone(),
                ConfigBase::AppConfig => paths.app_config.clone(),
                ConfigBase::CodexHome => paths
                    .codex_home
                    .clone()
                    .or_else(|| paths.home.as_ref().map(|home| home.join(".codex"))),
            };
            base.and_then(|base| fs::read_to_string(base.join(relative)).ok())
                .is_some_and(|text| registers_taskvoice(&text, *format))
        })
        .map(|(name, ..)| *name)
        .collect();
    IntegrationStatus {
        kitty_conf_configured: kitty_mappings.iter().any(|m| m.taskvoice_overlay),
        agy_mcp_configured: agents.contains(&AGY_AGENT),
        kitty_key_advice: old_kitty_key_advice(&kitty_mappings),
        agents,
        in_kitty: false,
        in_tmux: false,
    }
}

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

/// Append the [`KITTY_SNIPPET`] mappings whose keys are free to the `kitty.conf` at `path`,
/// unless it (or a file it includes) already maps `taskvoice --overlay`. Keys the user mapped are
/// left alone and named in the returned message, with the line to add for another key.
pub fn install_kitty_to_path(path: &Path) -> anyhow::Result<String> {
    // A missing file is simply empty; any other read error must stop us from appending blindly.
    let nothing_appended = || format!("could not read {}; nothing was appended", path.display());
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow::Error::from(e).context(nothing_appended())),
    };
    let mappings = read_kitty_mappings(path).with_context(nothing_appended)?;
    if mappings.iter().any(|m| m.taskvoice_overlay) {
        let mut message = format!(
            "✓ Kitty overlay binding already present in {}",
            path.display()
        );
        if let Some(advice) = old_kitty_key_advice(&mappings) {
            message.push_str(&format!("\n{advice}"));
        }
        return Ok(message);
    }

    let mut lines = Vec::new();
    let mut notes = Vec::new();
    for binding in &KITTY_BINDINGS {
        let key = kitty_conf::normalize_key(binding.key, "ctrl+shift");
        match mappings.iter().find(|m| m.key == key) {
            None => lines.push(binding.line()),
            Some(taken) => notes.push(format!(
                "  Left `{}` alone: {}:{} maps it already. To use another key, add a line like `map KEY launch --type=overlay --cwd=current {}`.",
                binding.key,
                display_path(&taken.file),
                taken.line,
                binding.command
            )),
        }
    }
    if lines.is_empty() {
        return Ok(format!(
            "Nothing appended to {}: every suggested key is mapped already.\n{}",
            path.display(),
            notes.join("\n")
        ));
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(file)?;
    }
    writeln!(file, "\n{KITTY_HEADER}\n{}", lines.join("\n"))?;
    let mut message = format!("✓ Appended Kitty overlay bindings to {}", path.display());
    for note in &notes {
        message.push_str(&format!("\n{note}"));
    }
    message.push_str("\n  Reload Kitty config with Ctrl+Shift+F5.");
    Ok(message)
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

    /// The suggested keys moved off Kitty's paste (`ctrl+shift+v`) and background-opacity
    /// (`ctrl+shift+a`) shortcuts to keys Kitty leaves free (DX-3).
    #[test]
    fn kitty_binding_text_uses_keys_kitty_leaves_free() {
        assert_eq!(
            run_install(InstallTarget::Kitty, false).unwrap(),
            "# Add to ~/.config/kitty/kitty.conf (or run `taskvoice install kitty --apply`):\n\n\
             # taskvoice overlays: capture, capture without the repository's project, and ask\n\
             map ctrl+shift+d launch --type=overlay --cwd=current taskvoice --overlay\n\
             map ctrl+shift+alt+d launch --type=overlay --cwd=current taskvoice --overlay --no-project\n\
             map ctrl+shift+i launch --type=overlay --cwd=current taskvoice ask --overlay\n"
        );
        let built: Vec<String> = KITTY_BINDINGS.iter().map(KittyBinding::line).collect();
        assert_eq!(
            KITTY_SNIPPET,
            format!("{KITTY_HEADER}\n{}\n", built.join("\n"))
        );
        assert_eq!(
            kitty_keys(),
            "ctrl+shift+d / ctrl+shift+alt+d / ctrl+shift+i"
        );
    }

    #[test]
    fn install_kitty_apply_leaves_keys_the_user_mapped_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        let original = "kitty_mod ctrl+shift\nmap kitty_mod+d new_tab\ninclude keys.conf\n";
        fs::write(&conf, original).unwrap();
        fs::write(
            tmp.path().join("keys.conf"),
            "map ctrl+shift+i>x close_window\n",
        )
        .unwrap();

        let message = install_kitty_to_path(&conf).unwrap();
        assert!(message.contains("Appended"), "{message}");
        assert!(
            message.contains("Left `ctrl+shift+d` alone:") && message.contains("kitty.conf:2"),
            "{message}"
        );
        assert!(
            message.contains("Left `ctrl+shift+i` alone:") && message.contains("keys.conf:1"),
            "{message}"
        );
        assert_eq!(
            fs::read_to_string(&conf).unwrap(),
            format!(
                "{original}\n{KITTY_HEADER}\nmap ctrl+shift+alt+d launch --type=overlay --cwd=current taskvoice --overlay --no-project\n"
            )
        );

        let all_taken = tmp.path().join("taken.conf");
        let taken = "map ctrl+shift+d a\nmap ctrl+shift+alt+d b\nmap ctrl+shift+i c\n";
        fs::write(&all_taken, taken).unwrap();
        let message = install_kitty_to_path(&all_taken).unwrap();
        assert!(message.starts_with("Nothing appended"), "{message}");
        assert_eq!(fs::read_to_string(&all_taken).unwrap(), taken);
    }

    #[test]
    fn old_overlay_keys_are_pointed_out_never_rewritten() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conf = tmp.path().join("kitty.conf");
        let old = "map ctrl+shift+v launch --type=overlay --cwd=current taskvoice --overlay\n\
                   map ctrl+shift+alt+v launch --type=overlay --cwd=current taskvoice --overlay --no-project\n\
                   map ctrl+shift+a launch --type=overlay --cwd=current taskvoice ask --overlay\n\
                   map ctrl+shift+i show_kitty_env_vars\n";
        fs::write(&conf, old).unwrap();
        let message = install_kitty_to_path(&conf).unwrap();
        assert!(message.contains("already present"), "{message}");
        assert!(
            message.contains("kitty.conf:1 maps taskvoice to `ctrl+shift+v`, which is Kitty's paste. To get it back, change `ctrl+shift+v` on that line to `ctrl+shift+d`"),
            "{message}"
        );
        assert!(
            message.contains("kitty.conf:3 maps taskvoice to `ctrl+shift+a`")
                && message.contains("to a free key"),
            "ctrl+shift+i is taken here: {message}"
        );
        assert!(!message.contains("ctrl+shift+alt+v"), "{message}");
        assert_eq!(fs::read_to_string(&conf).unwrap(), old);

        let current = tmp.path().join("current.conf");
        fs::write(&current, KITTY_SNIPPET).unwrap();
        let mappings = read_kitty_mappings(&current).unwrap();
        assert_eq!(old_kitty_key_advice(&mappings), None);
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
        let configured = |conf: &Path| {
            read_kitty_mappings(conf)
                .unwrap()
                .iter()
                .any(|m| m.taskvoice_overlay)
        };
        assert!(!configured(&conf));
        let msg = install_kitty_to_path(&conf).unwrap();
        assert!(msg.contains("Appended"));
        assert!(configured(&conf));
    }

    #[test]
    fn coding_agents_count_only_when_their_config_registers_taskvoice() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let app_config = tmp.path().join("app");
        let write = |path: PathBuf, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let paths = IntegrationPaths {
            home: Some(home.clone()),
            app_config: Some(app_config.clone()),
            codex_home: None,
            kitty_conf: Some(home.join(".config/kitty/kitty.conf")),
        };
        assert!(detect_integrations_in(&paths).agents.is_empty());

        // Claude Code, registered for one project only (its default local scope).
        write(
            home.join(".claude.json"),
            r#"{"numStartups": 3, "projects": {"/work/paper": {"mcpServers": {"taskvoice": {"command": "taskvoice", "args": ["mcp"]}}}}}"#,
        );
        // Codex, under another name but running taskvoice.
        write(
            home.join(".codex/config.toml"),
            "[mcp_servers.tasks]\ncommand = \"/opt/bin/taskvoice\"\nargs = [\"-p\", \"paper\", \"mcp\"]\n",
        );
        // Gemini CLI only mentions taskvoice in unrelated text: not a registration.
        write(
            home.join(".gemini/settings.json"),
            r#"{"mcpServers": {"other": {"command": "other-server", "args": ["taskvoice"]}}, "note": "taskvoice"}"#,
        );
        // VS Code's user `mcp.json` keeps servers under `servers`.
        write(
            app_config.join("Code/User/mcp.json"),
            r#"{"servers": {"taskvoice": {"type": "stdio", "command": "taskvoice", "args": ["mcp"]}}}"#,
        );
        // A file that does not parse counts as no registration.
        write(home.join(".cursor/mcp.json"), "{ not json");

        let status = detect_integrations_in(&paths);
        assert_eq!(status.agents, ["Claude Code", "Codex", "VS Code"]);
        assert!(!status.agy_mcp_configured);

        write(
            home.join(".gemini/config/mcp_config.json"),
            r#"{"mcpServers": {"taskvoice": {"command": "taskvoice", "args": ["mcp"]}}}"#,
        );
        let codex_home = tmp.path().join("codex");
        let status = detect_integrations_in(&IntegrationPaths {
            codex_home: Some(codex_home.clone()),
            ..paths.clone()
        });
        assert!(status.agy_mcp_configured);
        // `CODEX_HOME` moves Codex's config, so the one under the home folder no longer counts.
        assert_eq!(status.agents, ["Claude Code", "Antigravity", "VS Code"]);
        write(
            codex_home.join("config.toml"),
            "[mcp_servers.taskvoice]\ncommand = \"taskvoice\"\nargs = [\"mcp\"]\n",
        );
        let status = detect_integrations_in(&IntegrationPaths {
            codex_home: Some(codex_home),
            ..paths
        });
        assert_eq!(
            status.agents,
            ["Claude Code", "Codex", "Antigravity", "VS Code"]
        );
    }
}
