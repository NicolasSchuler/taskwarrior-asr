//! `taskvoice install hotkey`: the tools that can bind a global key to `taskvoice toggle` on
//! this system, and with `--tool` the recipe for one of them.
//!
//! Formats checked on 2026-12-22 against skhd's README, Hammerspoon's `hs.hotkey` docs,
//! Raycast's script-command docs (github.com/raycast/script-commands, ARGUMENTS.md), Karabiner's
//! `shell_command` and `from.modifiers` pages, the Hyprland wiki's Binds page (Lua `hl.bind`) and
//! the Sway man page. None was tried with the real tool by the project.

use std::path::Path;

use clap::ValueEnum;

use super::{shell_word, two_columns};

/// The systems hotkey recipes are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyPlatform {
    MacOs,
    Linux,
    /// Any other system: every tool is listed.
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

/// A tool that can start a command from a global key. The variant documentation is the `--help`
/// text of each value of `install hotkey --tool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HotkeyTool {
    /// The Shortcuts app that comes with macOS.
    Shortcuts,
    /// A Raycast script command (macOS).
    Raycast,
    /// skhd or skhd.zig (macOS).
    Skhd,
    /// Hammerspoon (macOS).
    Hammerspoon,
    /// Karabiner-Elements (macOS).
    Karabiner,
    /// GNOME's custom shortcuts (Linux).
    Gnome,
    /// KDE Plasma's shortcuts (Linux).
    Kde,
    /// Hyprland (Linux).
    Hyprland,
    /// Sway or i3 (Linux).
    #[value(alias = "i3")]
    Sway,
}

impl HotkeyTool {
    fn platform(self) -> HotkeyPlatform {
        match self {
            Self::Shortcuts | Self::Raycast | Self::Skhd | Self::Hammerspoon | Self::Karabiner => {
                HotkeyPlatform::MacOs
            }
            Self::Gnome | Self::Kde | Self::Hyprland | Self::Sway => HotkeyPlatform::Linux,
        }
    }

    /// The tool in the list of `install hotkey`.
    fn summary(self) -> &'static str {
        match self {
            Self::Shortcuts => "The Shortcuts app that comes with macOS",
            Self::Raycast => "A Raycast script command, also for typed tasks",
            Self::Skhd => "skhd or skhd.zig",
            Self::Hammerspoon => "Hammerspoon",
            Self::Karabiner => "Karabiner-Elements",
            Self::Gnome => "GNOME's custom shortcuts",
            Self::Kde => "KDE Plasma's shortcuts",
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway or i3",
        }
    }

    /// The recipe, which calls taskvoice at `exe` (`sh` is that path as one word for `sh`).
    fn recipe(self, exe: &str, sh: &str) -> String {
        match self {
            Self::Shortcuts => format!(
                "# Shortcuts app: New Shortcut → add \"Run Shell Script\" with\n\
                 {sh} toggle\n\
                 # then, in the shortcut's details, choose \"Add Keyboard Shortcut\".\n"
            ),
            Self::Raycast => format!(
                "#!/bin/bash\n\
                 # Save this as taskvoice.sh in a folder you add under Raycast Settings →\n\
                 # Extensions → + → Add Script Directory, then give it a hotkey.\n\
                 # With text it adds a task directly; without, it starts or stops a recording.\n\
                 # @raycast.schemaVersion 1\n\
                 # @raycast.title taskvoice\n\
                 # @raycast.mode silent\n\
                 # @raycast.argument1 {{ \"type\": \"text\", \"placeholder\": \"task (empty: record)\", \"optional\": true }}\n\
                 if [ -n \"$1\" ]; then exec {sh} add -- \"$1\"; else exec {sh} toggle; fi\n"
            ),
            Self::Skhd => format!(
                "# Add to ~/.skhdrc:\n\
                 ctrl + alt + cmd - v : {sh} toggle\n"
            ),
            Self::Hammerspoon => format!(
                "-- Add to ~/.hammerspoon/init.lua:\n\
                 hs.hotkey.bind({{\"ctrl\", \"alt\", \"cmd\"}}, \"v\", function()\n\
                 \x20 hs.task.new({}, nil, {{\"toggle\"}}):start()\n\
                 end)\n",
                lua_string(exe)
            ),
            Self::Karabiner => format!(
                "# Save this rule (without the lines starting with #) as\n\
                 # ~/.config/karabiner/assets/complex_modifications/taskvoice.json,\n\
                 # then enable it under Complex Modifications:\n\
                 {{\"title\": \"taskvoice\", \"rules\": [{{\"description\": \"ctrl+option+cmd+V: taskvoice toggle\",\n\
                 \x20 \"manipulators\": [{{\"type\": \"basic\",\n\
                 \x20   \"from\": {{\"key_code\": \"v\", \"modifiers\": {{\"mandatory\": [\"control\", \"option\", \"command\"]}}}},\n\
                 \x20   \"to\": [{{\"shell_command\": {}}}]}}]}}]}}\n",
                json_string(&format!("{sh} toggle"))
            ),
            Self::Gnome => gnome(sh),
            Self::Kde => format!(
                "# KDE Plasma: System Settings → Keyboard → Shortcuts → Add New → Command or Script,\n\
                 # with this command:\n\
                 {sh} toggle\n"
            ),
            Self::Hyprland => format!(
                "-- Current Hyprland (Lua configuration):\n\
                 hl.bind(\"SUPER + SHIFT + V\", hl.dsp.exec_cmd({}))\n\
                 -- Older Hyprland takes this line in hyprland.conf instead, without the dashes:\n\
                 -- bind = SUPER SHIFT, V, exec, {sh} toggle\n",
                lua_string(&format!("{sh} toggle"))
            ),
            Self::Sway => format!(
                "# Add to ~/.config/sway/config (or your i3 config):\n\
                 bindsym $mod+Shift+v exec {sh} toggle\n"
            ),
        }
    }
}

/// `path` as a Lua string literal.
fn lua_string(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `text` as a JSON string literal.
fn json_string(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// GNOME's custom shortcut, by hand or with `gsettings`.
fn gnome(sh: &str) -> String {
    let schema = "org.gnome.settings-daemon.plugins.media-keys";
    let path = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/taskvoice/";
    // gsettings parses values as GVariant literals; wrap a valid double-quoted GVariant string
    // literal inside POSIX single-quoted shell quoting so paths with spaces or `'` stay valid.
    let command = shell_word(&json_string(&format!("{sh} toggle")));
    format!(
        "# GNOME: Settings → Keyboard → View and Customize Shortcuts → Custom Shortcuts → +,\n\
         # with the command\n\
         {sh} toggle\n\
         \n# Or with gsettings:\n\
         gsettings set {schema}.custom-keybinding:{path} name 'taskvoice'\n\
         gsettings set {schema}.custom-keybinding:{path} command {command}\n\
         gsettings set {schema}.custom-keybinding:{path} binding '<Super><Shift>v'\n\
         # then add '{path}' to the list that\n\
         #   gsettings get {schema} custom-keybindings\n\
         # prints (keep the entries already there) with `gsettings set {schema} custom-keybindings \"[...]\"`.\n"
    )
}

/// The `install hotkey` text: the tools for `platform`, and how to print the recipe for one. The
/// rows fit `width` columns (`None`: a pipe, one line each).
pub fn hotkey_tools(platform: HotkeyPlatform, width: Option<usize>) -> String {
    let tools: Vec<HotkeyTool> = HotkeyTool::value_variants()
        .iter()
        .copied()
        .filter(|tool| platform == HotkeyPlatform::Other || tool.platform() == platform)
        .collect();
    let name = |tool: HotkeyTool| {
        tool.to_possible_value()
            .map(|value| value.get_name().to_string())
            .unwrap_or_default()
    };
    let rows: Vec<(String, &str)> = tools
        .iter()
        .map(|tool| (name(*tool), tool.summary()))
        .collect();
    let example = tools.first().copied().map(name).unwrap_or_default();
    format!(
        "A global key records from any app: press it once to start, again to stop and save.\nPick the tool that should listen for it:\n\n{}\nPrint the recipe for one of them:\n  taskvoice install hotkey --tool {example}\n",
        two_columns(&rows, width)
    )
}

/// The `install hotkey --tool TOOL` text, calling the taskvoice binary at `exe` by its absolute
/// path: hotkey daemons start commands with a minimal `PATH` that usually lacks the directory
/// taskvoice was installed to.
pub fn hotkey_recipe(tool: HotkeyTool, exe: &Path) -> String {
    let exe = exe.display().to_string();
    let key = match tool.platform() {
        HotkeyPlatform::Linux => "Super+Shift+V",
        _ => "ctrl+option+cmd+V (cmd+shift+V is often taken)",
    };
    let notes = format!(
        "# The key: {key}.\n\
         # Press it once to record, again to save. The recipe follows the tool's\n\
         # documentation; not every one was tried.\n\
         #\n\
         # If a capture fails:\n\
         # - Hotkey tools do not read your shell's startup files. An API key named by\n\
         # `api_key_env` must be set in the tool's own environment, and so must\n\
         # `TASKVOICE_TASK_BIN` if `task` is not on its PATH or in\n\
         # {}.\n\
         # - A capture goes to the repository your shell was last in, once the hook\n\
         # from `taskvoice install shell` is set up.\n\
         # - Nothing is lost: `taskvoice inbox` lists what waits for you, and\n\
         # `taskvoice doctor` shows the last error.\n",
        crate::taskwarrior::FALLBACK_TASK_DIRS.join(", ")
    );
    let notes = match tool {
        // A Lua configuration, where `#` starts no comment.
        HotkeyTool::Hammerspoon | HotkeyTool::Hyprland => notes
            .lines()
            .map(|line| format!("{}\n", line.replacen('#', "--", 1)))
            .collect(),
        _ => notes,
    };
    format!("{}\n{notes}", tool.recipe(&exe, &shell_word(&exe)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(tool: HotkeyTool, exe: &str) -> String {
        hotkey_recipe(tool, Path::new(exe))
    }

    #[test]
    fn the_list_names_the_tools_of_this_system_and_how_to_print_one() {
        let mac = hotkey_tools(HotkeyPlatform::MacOs, None);
        for tool in ["shortcuts", "raycast", "skhd", "hammerspoon", "karabiner"] {
            assert!(mac.contains(&format!("\n  {tool} ")), "{tool}: {mac}");
        }
        assert!(
            mac.ends_with("\n  taskvoice install hotkey --tool shortcuts\n"),
            "{mac}"
        );
        assert!(!mac.contains("gnome") && !mac.contains("toggle"), "{mac}");

        let linux = hotkey_tools(HotkeyPlatform::Linux, None);
        for tool in ["gnome", "kde", "hyprland", "sway"] {
            assert!(linux.contains(&format!("\n  {tool} ")), "{tool}: {linux}");
        }
        assert!(linux.contains("--tool gnome\n"), "{linux}");
        assert!(!linux.contains("skhd"), "{linux}");

        let all = hotkey_tools(HotkeyPlatform::Other, None);
        assert!(all.contains("skhd") && all.contains("hyprland"), "{all}");
    }

    #[test]
    fn each_recipe_binds_its_own_tool_to_the_absolute_binary_path() {
        let exe = "/home/me/bin/taskvoice";
        for (tool, line) in [
            (HotkeyTool::Shortcuts, "\n/home/me/bin/taskvoice toggle\n"),
            (
                HotkeyTool::Raycast,
                r#"exec /home/me/bin/taskvoice add -- "$1"; else exec /home/me/bin/taskvoice toggle; fi"#,
            ),
            (
                HotkeyTool::Skhd,
                "ctrl + alt + cmd - v : /home/me/bin/taskvoice toggle\n",
            ),
            (
                HotkeyTool::Hammerspoon,
                r#"hs.task.new("/home/me/bin/taskvoice", nil, {"toggle"}):start()"#,
            ),
            (
                HotkeyTool::Karabiner,
                r#"{"shell_command": "/home/me/bin/taskvoice toggle"}"#,
            ),
            (
                HotkeyTool::Gnome,
                r#"command '"/home/me/bin/taskvoice toggle"'"#,
            ),
            (HotkeyTool::Kde, "\n/home/me/bin/taskvoice toggle\n"),
            (
                HotkeyTool::Hyprland,
                "bind = SUPER SHIFT, V, exec, /home/me/bin/taskvoice toggle\n",
            ),
            (
                HotkeyTool::Sway,
                "bindsym $mod+Shift+v exec /home/me/bin/taskvoice toggle\n",
            ),
        ] {
            let text = recipe(tool, exe);
            assert!(text.contains(line), "{tool:?}: {text}");
            assert!(
                text.contains("`api_key_env` must be set in the tool's own"),
                "{text}"
            );
            assert!(text.contains("`TASKVOICE_TASK_BIN`"), "{text}");
            assert!(
                text.contains("/opt/homebrew/bin, /usr/local/bin, /usr/bin"),
                "{text}"
            );
        }
        let skhd = recipe(HotkeyTool::Skhd, exe);
        assert!(
            !skhd.contains("hs.task") && !skhd.contains("Raycast"),
            "{skhd}"
        );
        assert!(recipe(HotkeyTool::Hyprland, exe).contains(
            r#"hl.bind("SUPER + SHIFT + V", hl.dsp.exec_cmd("/home/me/bin/taskvoice toggle"))"#
        ));
        // A Lua configuration can be pasted whole: every note is a Lua comment.
        for tool in [HotkeyTool::Hammerspoon, HotkeyTool::Hyprland] {
            let text = recipe(tool, exe);
            assert!(!text.lines().any(|line| line.starts_with('#')), "{text}");
        }
        // A script starts with its interpreter line.
        assert!(recipe(HotkeyTool::Raycast, exe).starts_with("#!/bin/bash\n"));

        // The Karabiner rule is valid JSON once the comment lines are dropped.
        let rule: String = recipe(HotkeyTool::Karabiner, exe)
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect();
        let rule: serde_json::Value = serde_json::from_str(&rule).unwrap();
        assert_eq!(
            rule["rules"][0]["manipulators"][0]["to"][0]["shell_command"],
            "/home/me/bin/taskvoice toggle"
        );
    }

    /// A path with spaces or quotes stays one word for the shell, one Lua and one JSON string.
    #[test]
    fn an_odd_binary_path_is_quoted_for_each_tool() {
        let exe = "/Users/Jo O'Neil/bin/taskvoice";
        for (tool, line) in [
            (
                HotkeyTool::Skhd,
                r#"ctrl + alt + cmd - v : '/Users/Jo O'\''Neil/bin/taskvoice' toggle"#,
            ),
            (
                HotkeyTool::Hammerspoon,
                r#"hs.task.new("/Users/Jo O'Neil/bin/taskvoice", nil"#,
            ),
            (
                HotkeyTool::Karabiner,
                r#"{"shell_command": "'/Users/Jo O'\\''Neil/bin/taskvoice' toggle"}"#,
            ),
            (
                HotkeyTool::Gnome,
                r#"command '"'\''/Users/Jo O'\''\\'\'''\''Neil/bin/taskvoice'\'' toggle"'"#,
            ),
        ] {
            let text = recipe(tool, exe);
            assert!(text.contains(line), "{tool:?}: {text}");
        }
    }
}
