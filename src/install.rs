//! `taskvoice install TARGET`: snippets that connect taskvoice to terminals (Kitty, tmux,
//! Zellij, WezTerm), the shell, global hotkey tools, coding agents over MCP, and the reusable
//! coding-agent skill (`skill`), plus the detection `doctor` uses to report which of them are
//! set up ([`detect_integrations`]).
//!
//! `InstallTarget::apply` is the one place that decides what `--apply` does for a target:
//! nothing for the targets that only print text (the command line refuses `--apply` for them),
//! append the free Kitty keys to `kitty.conf`, run a coding agent's own registration command,
//! add one entry to an agent's JSON settings file, keeping the rest of it (see `json_edit`):
//! an MCP server, or the session-end hook of `taskvoice harvest` (`harvest`), or install the
//! embedded `SKILL.md` into an agent's skills folder (`skill`).
//! Without `--apply` nothing is changed. Every change can be repeated: an entry that already
//! runs taskvoice is left alone, and a different entry under taskvoice's name is never replaced.
//! Older versions suggested Kitty's own paste and background-opacity keys; those mappings are
//! pointed out (by `doctor` and by `install kitty --apply`) but never rewritten.

use std::path::{Path, PathBuf};

use clap::ValueEnum;

use crate::config::home_dir;

mod agents;
mod harvest;
mod hotkeys;
mod json_edit;
mod kitty_conf;
mod shell;
mod skill;
mod terminals;

pub use hotkeys::{HotkeyPlatform, hotkey_snippet};
pub(crate) use kitty_conf::read_mappings as read_kitty_mappings;
pub use shell::ShellKind;
pub use skill::SkillDestination;
pub(crate) use terminals::old_kitty_key_advice;
pub use terminals::{install_kitty, kitty_keys};

/// What `taskvoice install` can set up. The variant documentation is the `--help` text of each
/// value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InstallTarget {
    /// Kitty overlay keys (`--apply` appends the free ones to kitty.conf).
    Kitty,
    /// A tmux key that opens taskvoice in a popup in the current pane's folder.
    Tmux,
    /// A Zellij key that opens taskvoice in a floating pane.
    Zellij,
    /// A WezTerm key that opens taskvoice in a split pane.
    Wezterm,
    /// Short aliases and the hook that remembers your last repository (`--shell` for a ready
    /// version for zsh, bash, fish or nushell).
    Shell,
    /// Global hotkey bindings for `taskvoice toggle` (skhd, Hammerspoon, Shortcuts, Raycast,
    /// Karabiner, GNOME, KDE, Hyprland, Sway/i3).
    Hotkey,
    /// Claude Code (`--apply` runs `claude mcp add --scope user`).
    Claude,
    /// OpenAI Codex (`--apply` runs `codex mcp add`).
    Codex,
    /// Gemini CLI (`--apply` runs `gemini mcp add -s user`).
    Gemini,
    /// Cursor (`--apply` adds the server to ~/.cursor/mcp.json).
    Cursor,
    /// VS Code and GitHub Copilot (`--apply` adds the server to ~/.copilot/mcp-config.json).
    Vscode,
    /// Zed (prints the `context_servers` entry for its settings).
    Zed,
    /// Claude Desktop (`--apply` adds the server to claude_desktop_config.json).
    ClaudeDesktop,
    /// The Antigravity CLI (`--apply` runs `agy mcp add`).
    Agy,
    /// Claude Code's session-end hook for `taskvoice harvest` (`--apply` adds it to
    /// ~/.claude/settings.json).
    ClaudeHarvest,
    /// Codex's session-end hook for `taskvoice harvest` (`--apply` adds it to
    /// ~/.codex/hooks.json).
    CodexHarvest,
    /// Reusable coding-agent skill (prints `SKILL.md`; `--apply` installs it to
    /// ~/.agents/skills/taskvoice/SKILL.md or `--to`/`--dir`).
    Skill,
}

/// Options for [`run_install`].
#[derive(Debug, Clone, Copy, Default)]
pub struct InstallOptions<'a> {
    pub apply: bool,
    pub shell: Option<ShellKind>,
    pub skill_destination: Option<SkillDestination>,
    pub skill_dir: Option<&'a Path>,
}

/// What `--apply` does for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Apply {
    /// Nothing: the target only prints text, and the note says what to do with it.
    PrintOnly(&'static str),
    /// Append the free mappings to the terminal's configuration file.
    AppendFile,
    /// Run the agent's own command for registering a server.
    AgentCommand,
    /// Add one entry to the agent's JSON settings file.
    JsonEntry,
    /// Write the embedded `SKILL.md` into the chosen skills folder.
    SkillFile,
}

impl InstallTarget {
    /// What `--apply` does for this target.
    pub(crate) fn apply(self) -> Apply {
        match self {
            Self::Kitty => Apply::AppendFile,
            Self::Tmux => Apply::PrintOnly(
                "`install tmux` only prints a binding, so there is nothing to `--apply`: run `taskvoice install tmux` and add the line to ~/.tmux.conf",
            ),
            Self::Zellij => Apply::PrintOnly(
                "`install zellij` only prints a binding, so there is nothing to `--apply`: run `taskvoice install zellij` and add it to the keybinds of your Zellij config.kdl",
            ),
            Self::Wezterm => Apply::PrintOnly(
                "`install wezterm` only prints a binding, so there is nothing to `--apply`: run `taskvoice install wezterm` and add it to the keys in your wezterm.lua",
            ),
            Self::Shell => Apply::PrintOnly(
                "`install shell` only prints a snippet, so there is nothing to `--apply`: run `taskvoice install shell` and paste its output into ~/.zshrc or ~/.bashrc, or load `taskvoice install shell --shell SHELL` from your shell's startup file as its first lines say",
            ),
            Self::Hotkey => Apply::PrintOnly(
                "`install hotkey` only prints examples, so there is nothing to `--apply`: run `taskvoice install hotkey` and copy the binding for your tool into its config (~/.skhdrc, ~/.hammerspoon/init.lua, hyprland.conf, the Sway/i3 config, or the app's settings)",
            ),
            Self::Zed => Apply::PrintOnly(
                "`install zed` only prints the entry, so there is nothing to `--apply`: run `taskvoice install zed` and add it to Zed's settings.json",
            ),
            Self::ClaudeHarvest | Self::CodexHarvest => Apply::JsonEntry,
            Self::Skill => Apply::SkillFile,
            agent => agents::agent(agent).map_or(
                Apply::PrintOnly("nothing to apply for this target"),
                agents::Agent::apply,
            ),
        }
    }
}

/// Why `--apply` cannot be used with `target`, for targets that only print text.
pub fn print_only_note(target: InstallTarget) -> Option<&'static str> {
    match target.apply() {
        Apply::PrintOnly(note) => Some(note),
        _ => None,
    }
}

/// The text `taskvoice install TARGET` prints, after doing what `options.apply` asks for.
/// `options.shell` picks the shell of `install shell`; `options.skill_destination` and
/// `options.skill_dir` select where `install skill --apply` writes; `read_tools` names the MCP
/// tools an agent may run without asking (`mcp::auto_approved_tool_names`).
pub fn run_install(
    target: InstallTarget,
    options: InstallOptions<'_>,
    read_tools: &[&str],
) -> anyhow::Result<String> {
    let exe = taskvoice_exe();
    let mut out = match target {
        InstallTarget::Kitty => install_kitty(options.apply)?,
        InstallTarget::Tmux => terminals::tmux_snippet(),
        InstallTarget::Zellij => terminals::zellij_snippet(),
        InstallTarget::Wezterm => terminals::wezterm_snippet(),
        InstallTarget::Shell => shell::shell_snippet(options.shell),
        InstallTarget::Hotkey => hotkey_snippet(HotkeyPlatform::current(), &exe),
        InstallTarget::ClaudeHarvest => harvest::install(
            harvest::HookAgent::Claude,
            options.apply,
            &IntegrationPaths::from_env(),
            &exe,
        )?,
        InstallTarget::CodexHarvest => harvest::install(
            harvest::HookAgent::Codex,
            options.apply,
            &IntegrationPaths::from_env(),
            &exe,
        )?,
        InstallTarget::Skill => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            skill::install(
                options.apply,
                options.skill_destination,
                options.skill_dir,
                &IntegrationPaths::from_env(),
                &cwd,
            )?
        }
        agent => agents::install(
            agent,
            options.apply,
            &IntegrationPaths::from_env(),
            &exe,
            read_tools,
        )?,
    };
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// The coding agents whose command is on `PATH`, as `(name, install target)`, for the next
/// steps `taskvoice init` suggests.
pub fn agents_on_path() -> Vec<(&'static str, &'static str)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    agents::on_path(&std::env::split_paths(&path).collect::<Vec<_>>())
}

/// The path to call taskvoice by from configuration files that do not use your shell's `PATH`
/// (hotkey daemons, coding agents started from a desktop launcher): the `taskvoice` found on
/// `PATH` when it is this binary (a stable link, such as Homebrew's, that survives upgrades),
/// else this binary's own path, or the bare name when neither can be found.
fn taskvoice_exe() -> PathBuf {
    let Ok(current) = std::env::current_exe() else {
        return PathBuf::from("taskvoice");
    };
    let on_path = std::env::var_os("PATH").and_then(|path| {
        crate::taskwarrior::find_executable(std::env::split_paths(&path), "taskvoice")
    });
    match on_path {
        Some(found)
            if found.canonicalize().ok().is_some()
                && found.canonicalize().ok() == current.canonicalize().ok() =>
        {
            std::path::absolute(&found).unwrap_or(found)
        }
        _ => current,
    }
}

/// `path` as one word for `sh`: unchanged when it holds only safe characters, else single-quoted.
pub(crate) fn shell_word(path: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c);
    if !path.is_empty() && path.chars().all(safe) {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// Which integrations are set up, judged from their config files: `kitty.conf` (or a file it
/// includes) maps `taskvoice --overlay`, and a coding agent's MCP configuration registers a
/// server that runs `taskvoice` (see [`detect_integrations`]). Also whether this process runs
/// inside Kitty, and inside tmux there.
#[derive(Debug, Clone, Default)]
pub struct IntegrationStatus {
    pub kitty_conf_configured: bool,
    /// How to move overlay keys in the user's `kitty.conf` off Kitty's own paste and
    /// background-opacity keys, one line per mapping; `None` when no mapping takes them.
    pub kitty_key_advice: Option<String>,
    /// The coding agents whose configuration registers taskvoice's MCP server, in a fixed order
    /// (`Claude Code`, `Codex`, `Gemini CLI`, `Antigravity`, `Cursor`, `VS Code`,
    /// `Claude Desktop`, `Zed`).
    pub agents: Vec<&'static str>,
    pub in_kitty: bool,
    pub in_tmux: bool,
}

/// Where [`detect_integrations_in`] and the agent targets look: the home folder, the folder
/// desktop apps keep their settings in (`~/Library/Application Support` on macOS, else
/// `$XDG_CONFIG_HOME` or `~/.config`), `$XDG_CONFIG_HOME` or `~/.config` on every system (Zed),
/// Codex's `CODEX_HOME` and Copilot's `COPILOT_HOME` when set, and `kitty.conf`.
#[derive(Debug, Clone)]
pub(crate) struct IntegrationPaths {
    pub home: Option<PathBuf>,
    pub app_config: Option<PathBuf>,
    pub xdg_config: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub copilot_home: Option<PathBuf>,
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
        let xdg_config =
            var("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
        let app_config = if cfg!(target_os = "macos") {
            home.as_ref()
                .map(|home| home.join("Library/Application Support"))
        } else {
            xdg_config.clone()
        };
        Self {
            app_config,
            xdg_config,
            codex_home: var("CODEX_HOME"),
            copilot_home: var("COPILOT_HOME"),
            kitty_conf: terminals::kitty_conf_path().ok(),
            home,
        }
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
    let agents = agents::registered(paths);
    IntegrationStatus {
        kitty_conf_configured: kitty_mappings.iter().any(|m| m.taskvoice_overlay),
        kitty_key_advice: old_kitty_key_advice(&kitty_mappings),
        agents,
        in_kitty: false,
        in_tmux: false,
    }
}

/// The read-only tool allowlist `install agy` prints, derived from the MCP tool table.
#[cfg(test)]
pub(crate) fn agy_allowlist_snippet(read_tools: &[&str]) -> String {
    agents::agy_allowlist(read_tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_only_targets_explain_themselves_and_the_rest_can_apply() {
        for target in InstallTarget::value_variants() {
            let note = print_only_note(*target);
            match target.apply() {
                Apply::PrintOnly(_) => assert!(
                    note.is_some_and(|n| n.contains("nothing to `--apply`")),
                    "{target:?}"
                ),
                _ => assert!(note.is_none(), "{target:?}"),
            }
        }
        assert_eq!(InstallTarget::Kitty.apply(), Apply::AppendFile);
        assert_eq!(InstallTarget::Claude.apply(), Apply::AgentCommand);
        assert_eq!(InstallTarget::Cursor.apply(), Apply::JsonEntry);
        assert_eq!(InstallTarget::Skill.apply(), Apply::SkillFile);
        assert!(matches!(InstallTarget::Zed.apply(), Apply::PrintOnly(_)));
    }

    #[test]
    fn every_target_prints_text_ending_in_a_newline_without_applying() {
        for target in InstallTarget::value_variants() {
            if *target == InstallTarget::Kitty {
                continue; // Reads the real kitty.conf only with --apply; covered separately.
            }
            let text = run_install(*target, InstallOptions::default(), &[]).unwrap();
            assert!(
                text.ends_with('\n') && !text.trim().is_empty(),
                "{target:?}: {text}"
            );
        }
    }

    #[test]
    fn shell_words_are_quoted_only_when_needed() {
        assert_eq!(
            shell_word("/opt/homebrew/bin/taskvoice"),
            "/opt/homebrew/bin/taskvoice"
        );
        assert_eq!(
            shell_word("/Users/Jo O'Neil/bin/tv"),
            "'/Users/Jo O'\\''Neil/bin/tv'"
        );
    }
}
