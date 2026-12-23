//! `taskvoice install [TARGET]`: the list of targets ([`install_targets`]), and snippets that connect taskvoice to terminals (Kitty, tmux,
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
use crate::ui::views;

mod agents;
mod harvest;
mod hotkeys;
mod json_edit;
mod kitty_conf;
mod shell;
mod skill;
mod terminals;

pub use hotkeys::{HotkeyPlatform, HotkeyTool, hotkey_recipe, hotkey_tools};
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
    /// A global key for `taskvoice toggle`: lists the tools that can bind one on this system
    /// (`--tool` prints the recipe for one).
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

/// The targets as `taskvoice install` alone lists them, by what they are for. Every target is
/// in exactly one group (a test checks it).
const TARGET_GROUPS: &[(&str, &[(InstallTarget, &str)])] = &[
    (
        "Start a capture with a key",
        &[
            (InstallTarget::Hotkey, "From any app, without a terminal"),
            (InstallTarget::Kitty, "In a Kitty overlay"),
            (InstallTarget::Tmux, "In a tmux popup"),
            (InstallTarget::Zellij, "In a Zellij pane"),
            (InstallTarget::Wezterm, "In a WezTerm pane"),
        ],
    ),
    (
        "Your shell",
        &[(
            InstallTarget::Shell,
            "Short commands, and the last repository for the hotkey",
        )],
    ),
    (
        "Let a coding agent use your tasks and findings",
        &[
            (InstallTarget::Claude, "Claude Code"),
            (InstallTarget::Codex, "Codex"),
            (InstallTarget::Gemini, "Gemini CLI"),
            (InstallTarget::Agy, agents::AGY_NAME),
            (InstallTarget::Cursor, "Cursor"),
            (InstallTarget::Vscode, "VS Code and GitHub Copilot"),
            (InstallTarget::ClaudeDesktop, "Claude Desktop"),
            (InstallTarget::Zed, "Zed"),
            (
                InstallTarget::Skill,
                "Instructions any of them can read (SKILL.md)",
            ),
        ],
    ),
    (
        "Get findings proposed when an agent's session ends",
        &[
            (InstallTarget::ClaudeHarvest, "Claude Code"),
            (InstallTarget::CodexHarvest, "Codex"),
        ],
    ),
];

/// What `taskvoice install` without a target shows: every target, by what it is for. The rows
/// fit `width` columns (`None`: a pipe, one line each).
pub(crate) fn install_targets(width: Option<usize>) -> String {
    let mut out =
        String::from("Pick what to set up. Its setup is printed; only `--apply` changes a file.\n");
    for (heading, targets) in TARGET_GROUPS {
        let rows: Vec<(String, &str)> = targets
            .iter()
            .map(|(target, summary)| (target.name(), *summary))
            .collect();
        out.push_str(&format!("\n{heading}:\n{}", two_columns(&rows, width)));
    }
    out.push_str(
        "\nPrint one setup:\n  taskvoice install hotkey\nEvery option: `taskvoice install --help`\n",
    );
    out
}

/// `rows` as indented lines with their second column aligned. In a terminal `width` columns wide
/// a long summary goes on under itself, or below its name when that column would be too narrow.
fn two_columns(rows: &[(String, &str)], width: Option<usize>) -> String {
    // The longest target name, so that every list of names lines up.
    const NAMES: usize = "claude-desktop".len();
    const SUMMARY_AT: usize = NAMES + 4;
    const BELOW: usize = 6;
    let below = width.is_some_and(|width| width < SUMMARY_AT + 20);
    rows.iter()
        .map(|(name, summary)| {
            let (start, indent) = if below {
                (format!("  {name}\n{:BELOW$}", ""), BELOW)
            } else {
                (format!("  {name:<NAMES$}  "), SUMMARY_AT)
            };
            let lines = match width {
                Some(width) => views::wrap_words(summary, width.saturating_sub(indent).max(1)),
                None => vec![(*summary).to_string()],
            };
            format!("{start}{}\n", lines.join(&format!("\n{:indent$}", "")))
        })
        .collect()
}

/// `text` for a terminal `width` columns wide: sentences and comments break between words, a
/// comment keeping its marker on every line. Any other line is there to be copied and stays
/// whole, as does a comment that is not a sentence (indented, or a `@` directive).
fn wrap_sentences(text: &str, width: usize, only_sentences: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let marker = ["# ", "// ", "-- "].into_iter().find(|marker| {
            line.strip_prefix(marker)
                .is_some_and(|rest| !rest.starts_with([' ', '@']))
        });
        match marker {
            Some(marker) if !only_sentences => {
                let wrapped = views::wrap_prose(line, width.saturating_sub(marker.len() - 2), 0);
                out.push_str(&wrapped.replace("\n  ", &format!("\n{marker}")));
            }
            None if only_sentences || line.starts_with("✓ ") => {
                out.push_str(&views::wrap_prose(line, width, 0));
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// Options for [`run_install`].
#[derive(Debug, Clone, Copy, Default)]
pub struct InstallOptions<'a> {
    pub apply: bool,
    pub shell: Option<ShellKind>,
    /// The tool of `install hotkey` to print the recipe for; `None` lists the tools.
    pub hotkey_tool: Option<HotkeyTool>,
    pub skill_destination: Option<SkillDestination>,
    pub skill_dir: Option<&'a Path>,
    /// Columns at which sentences and comments wrap; `None` (a pipe) leaves every line whole.
    pub width: Option<usize>,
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
    /// The target's name on the command line.
    fn name(self) -> String {
        self.to_possible_value()
            .map(|value| value.get_name().to_string())
            .unwrap_or_default()
    }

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
                "`install hotkey` only prints recipes, so there is nothing to `--apply`: run `taskvoice install hotkey` for the list of tools, then add `--tool NAME` and follow what it prints",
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
/// `options.shell` picks the shell of `install shell` and `options.hotkey_tool` the recipe of
/// `install hotkey`; `options.skill_destination` and `options.skill_dir` select where `install
/// skill --apply` writes; `read_tools` names the MCP tools an agent may run without asking
/// (`mcp::auto_approved_tool_names`).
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
        InstallTarget::Hotkey => match options.hotkey_tool {
            Some(tool) => hotkey_recipe(tool, &exe),
            None => hotkey_tools(HotkeyPlatform::current(), options.width),
        },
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
    // `install skill` prints a file to save as it is.
    let only_file = target == InstallTarget::Skill && !options.apply;
    if let Some(width) = options.width.filter(|_| !only_file) {
        let only_sentences = match target {
            InstallTarget::Kitty | InstallTarget::Skill => options.apply,
            InstallTarget::Hotkey => options.hotkey_tool.is_none(),
            _ => false,
        };
        out = wrap_sentences(&out, width, only_sentences);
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
    fn the_target_list_names_every_target_once_and_fits_80_columns() {
        let list = install_targets(None);
        for target in InstallTarget::value_variants() {
            let rows = list
                .lines()
                .filter(|line| line.starts_with(&format!("  {} ", target.name())))
                .count();
            assert_eq!(rows, 1, "{target:?}: {list}");
        }
        for line in list.lines() {
            assert!(line.chars().count() <= 80, "{line:?}");
        }
        // Narrower, a summary goes on under itself or starts below its name.
        let narrow = install_targets(Some(40));
        assert!(
            narrow.contains("  vscode          VS Code and GitHub\n                  Copilot\n"),
            "{narrow}"
        );
        let below = install_targets(Some(30));
        assert!(
            below.contains("  hotkey\n      From any app, without a\n      terminal\n"),
            "{below}"
        );
    }

    /// In a terminal, comments and sentences wrap at words and stay comments; what is there to
    /// be copied keeps its lines, so pasting it still works.
    #[test]
    fn sentences_wrap_in_a_terminal_and_lines_to_copy_stay_whole() {
        let print = |target, tool, width| {
            let options = InstallOptions {
                hotkey_tool: tool,
                width,
                ..InstallOptions::default()
            };
            run_install(target, options, &["list_todos"]).unwrap()
        };
        for (target, tool) in [
            (InstallTarget::Tmux, None),
            (InstallTarget::Zellij, None),
            (InstallTarget::Wezterm, None),
            (InstallTarget::Shell, None),
            (InstallTarget::Claude, None),
            (InstallTarget::Hotkey, Some(HotkeyTool::Raycast)),
            (InstallTarget::Hotkey, Some(HotkeyTool::Hammerspoon)),
        ] {
            let whole = print(target, tool, None);
            let narrow = print(target, tool, Some(40));
            let is_sentence = |line: &&str| {
                ["# ", "// ", "-- "].iter().any(|m| line.starts_with(m))
                    && !line.starts_with("# @")
                    && !line.starts_with("#  ")
            };
            let code = |text: &str| -> Vec<String> {
                text.lines()
                    .filter(|line| !is_sentence(line))
                    .map(String::from)
                    .collect()
            };
            assert_eq!(code(&whole), code(&narrow), "{target:?}");
            for line in narrow.lines().filter(is_sentence) {
                assert!(
                    line.chars().count() <= 40 || line.contains(['`', '/']),
                    "{target:?}: {line:?}"
                );
            }
            let words = |text: &str| {
                text.split_whitespace()
                    .filter(|word| !["#", "//", "--"].contains(word))
                    .map(String::from)
                    .collect::<Vec<_>>()
            };
            assert_eq!(words(&whole), words(&narrow), "{target:?}");
        }
        // The reusable skill is a file: its Markdown is never rewrapped.
        assert_eq!(
            print(InstallTarget::Skill, None, Some(40)),
            print(InstallTarget::Skill, None, None)
        );
        let list = print(InstallTarget::Hotkey, None, Some(40));
        assert!(
            list.lines().all(|line| line.chars().count() <= 48),
            "{list}"
        );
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
