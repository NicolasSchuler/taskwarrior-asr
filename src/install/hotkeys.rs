//! `taskvoice install hotkey`: recipes that bind a global key to `taskvoice toggle`.
//!
//! Formats checked on 2026-12-22 against skhd's README, Hammerspoon's `hs.hotkey` docs,
//! Raycast's script-command docs (github.com/raycast/script-commands, ARGUMENTS.md), Karabiner's
//! `shell_command` and `from.modifiers` pages, the Hyprland wiki's Binds page (Lua `hl.bind`) and
//! the Sway man page. None was tried with the real tool by the project.

use std::path::Path;

use super::shell_word;

/// Platforms with hotkey examples in `taskvoice install hotkey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyPlatform {
    /// macOS Shortcuts, Raycast, skhd, Hammerspoon and Karabiner.
    MacOs,
    /// GNOME, KDE, Hyprland and Sway / i3.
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

/// `path` as a Lua string literal.
fn lua_string(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `text` as a JSON string literal.
fn json_string(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn macos(exe: &str, sh: &str) -> String {
    format!(
        "\n## macOS — the suggested key is ctrl+option+cmd+V (cmd+shift+V is often taken)\n\
         \n# Shortcuts app (built in): New Shortcut → add \"Run Shell Script\" with\n\
         #   {sh} toggle\n\
         # then, in the shortcut's details, choose \"Add Keyboard Shortcut\".\n\
         \n# Raycast script command: save as taskvoice.sh in a folder you add under\n\
         # Raycast Settings → Extensions → + → Add Script Directory, then give it a hotkey.\n\
         # With text it adds a task directly; without, it starts or stops a recording.\n\
         #!/bin/bash\n\
         # @raycast.schemaVersion 1\n\
         # @raycast.title taskvoice\n\
         # @raycast.mode silent\n\
         # @raycast.argument1 {{ \"type\": \"text\", \"placeholder\": \"task (empty: record)\", \"optional\": true }}\n\
         if [ -n \"$1\" ]; then exec {sh} add -- \"$1\"; else exec {sh} toggle; fi\n\
         \n# skhd or skhd.zig (same syntax) — ~/.skhdrc:\n\
         ctrl + alt + cmd - v : {sh} toggle\n\
         \n# Hammerspoon — ~/.hammerspoon/init.lua:\n\
         hs.hotkey.bind({{\"ctrl\", \"alt\", \"cmd\"}}, \"v\", function()\n\
         \x20 hs.task.new({}, nil, {{\"toggle\"}}):start()\n\
         end)\n\
         \n# Karabiner-Elements — a rule for ~/.config/karabiner/assets/complex_modifications/taskvoice.json:\n\
         {{\"title\": \"taskvoice\", \"rules\": [{{\"description\": \"ctrl+option+cmd+V: taskvoice toggle\",\n\
         \x20 \"manipulators\": [{{\"type\": \"basic\",\n\
         \x20   \"from\": {{\"key_code\": \"v\", \"modifiers\": {{\"mandatory\": [\"control\", \"option\", \"command\"]}}}},\n\
         \x20   \"to\": [{{\"shell_command\": {}}}]}}]}}]}}\n",
        lua_string(exe),
        json_string(&format!("{sh} toggle")),
    )
}

fn linux(sh: &str) -> String {
    let gnome = "org.gnome.settings-daemon.plugins.media-keys";
    let path = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/taskvoice/";
    // gsettings parses values as GVariant literals; wrap a valid double-quoted GVariant string
    // literal inside POSIX single-quoted shell quoting so paths with spaces or `'` stay valid.
    let gsettings_cmd = shell_word(&json_string(&format!("{sh} toggle")));
    format!(
        "\n## Linux — the suggested key is Super+Shift+V\n\
         \n# GNOME: Settings → Keyboard → View and Customize Shortcuts → Custom Shortcuts → +,\n\
         # command `{sh} toggle`. Or with gsettings:\n\
         gsettings set {gnome}.custom-keybinding:{path} name 'taskvoice'\n\
         gsettings set {gnome}.custom-keybinding:{path} command {gsettings_cmd}\n\
         gsettings set {gnome}.custom-keybinding:{path} binding '<Super><Shift>v'\n\
         # then add '{path}' to the list that\n\
         #   gsettings get {gnome} custom-keybindings\n\
         # prints (keep the entries already there) with `gsettings set {gnome} custom-keybindings \"[...]\"`.\n\
         \n# KDE Plasma: System Settings → Keyboard → Shortcuts → Add New → Command or Script,\n\
         # command `{sh} toggle`.\n\
         \n# Hyprland — Lua configuration (current Hyprland):\n\
         hl.bind(\"SUPER + SHIFT + V\", hl.dsp.exec_cmd({}))\n\
         # Hyprland — older hyprland.conf:\n\
         bind = SUPER SHIFT, V, exec, {sh} toggle\n\
         \n# Sway / i3 — ~/.config/sway/config:\n\
         bindsym $mod+Shift+v exec {sh} toggle\n",
        lua_string(&format!("{sh} toggle")),
    )
}

/// The `install hotkey` text for `platform`, calling the taskvoice binary at `exe` by its
/// absolute path: hotkey daemons start commands with a minimal `PATH` that usually lacks the
/// directory taskvoice was installed to.
pub fn hotkey_snippet(platform: HotkeyPlatform, exe: &Path) -> String {
    let exe = exe.display().to_string();
    let sh = shell_word(&exe);
    let mut out = String::from(
        "# Global hotkey calling `taskvoice toggle` (press once to record, press again to save).\n\
         # Pick one recipe. These follow each tool's documentation and were not all tried.\n",
    );
    match platform {
        HotkeyPlatform::MacOs => {
            out.push_str("# Showing the macOS examples (detected platform).\n");
            out.push_str(&macos(&exe, &sh));
        }
        HotkeyPlatform::Linux => {
            out.push_str("# Showing the Linux examples (detected platform).\n");
            out.push_str(&linux(&sh));
        }
        HotkeyPlatform::Other => {
            out.push_str("# Showing the examples for every supported platform.\n");
            out.push_str(&macos(&exe, &sh));
            out.push_str(&linux(&sh));
        }
    }
    out.push_str(&format!(
        "\n# Notes:\n\
         # - Hotkey daemons do not read your shell's rc files. An API key referenced through\n\
         #   `api_key_env` must be set in the daemon's own environment, or the capture fails.\n\
         # - Set `TASKVOICE_TASK_BIN` (in that environment) to pin the Taskwarrior binary; otherwise\n\
         #   taskvoice looks for `task` on PATH, then in {}.\n\
         # - Outside a terminal, captures go to the repository your shell was last in when the\n\
         #   hook from `taskvoice install shell` is set up.\n\
         # - Failed hotkey captures are kept for `taskvoice retry`; `taskvoice doctor` shows the\n\
         #   last error the hotkey worker logged.\n",
        crate::taskwarrior::FALLBACK_TASK_DIRS.join(", ")
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_snippet_shows_the_detected_platform_with_the_absolute_binary_path() {
        let exe = Path::new("/Users/me/.cargo/bin/taskvoice");
        let mac = hotkey_snippet(HotkeyPlatform::MacOs, exe);
        assert!(mac.contains("Showing the macOS examples"), "{mac}");
        assert!(
            mac.contains("ctrl + alt + cmd - v : /Users/me/.cargo/bin/taskvoice toggle\n"),
            "{mac}"
        );
        assert!(
            mac.contains(
                r#"hs.task.new("/Users/me/.cargo/bin/taskvoice", nil, {"toggle"}):start()"#
            ),
            "{mac}"
        );
        assert!(
            mac.contains(r#"exec /Users/me/.cargo/bin/taskvoice add -- "$1"; else"#),
            "{mac}"
        );
        assert!(!mac.contains("cmd + shift - v"), "{mac}");
        assert!(
            !mac.contains("Hyprland") && !mac.contains("bindsym"),
            "{mac}"
        );
        // The Karabiner rule is valid JSON once the comment lines are dropped.
        let rule: String = mac
            .lines()
            .skip_while(|line| !line.starts_with("{\"title\""))
            .take_while(|line| !line.is_empty())
            .collect();
        let rule: serde_json::Value = serde_json::from_str(&rule).unwrap();
        assert_eq!(
            rule["rules"][0]["manipulators"][0]["to"][0]["shell_command"],
            "/Users/me/.cargo/bin/taskvoice toggle"
        );

        let linux = hotkey_snippet(HotkeyPlatform::Linux, Path::new("/home/me/bin/taskvoice"));
        assert!(linux.contains("Showing the Linux examples"), "{linux}");
        assert!(
            linux.contains("bind = SUPER SHIFT, V, exec, /home/me/bin/taskvoice toggle\n"),
            "{linux}"
        );
        assert!(
            linux.contains(
                r#"hl.bind("SUPER + SHIFT + V", hl.dsp.exec_cmd("/home/me/bin/taskvoice toggle"))"#
            ),
            "{linux}"
        );
        assert!(
            linux.contains("bindsym $mod+Shift+v exec /home/me/bin/taskvoice toggle\n"),
            "{linux}"
        );
        assert!(
            linux.contains(r#"command '"/home/me/bin/taskvoice toggle"'"#),
            "{linux}"
        );
        assert!(
            !linux.contains("skhd") && !linux.contains("hs.task"),
            "{linux}"
        );

        let all = hotkey_snippet(HotkeyPlatform::Other, exe);
        assert!(all.contains("skhd") && all.contains("Hyprland"), "{all}");

        for text in [&mac, &linux, &all] {
            assert!(text.contains("`api_key_env` must be set in the daemon's own environment"));
            assert!(text.contains("Set `TASKVOICE_TASK_BIN`"));
            assert!(text.contains("/opt/homebrew/bin, /usr/local/bin, /usr/bin"));
        }

        // A path with spaces or quotes stays one word for the shell, one Lua and one JSON string.
        let odd = hotkey_snippet(
            HotkeyPlatform::Other,
            Path::new("/Users/Jo O'Neil/bin/taskvoice"),
        );
        assert!(
            odd.contains(r#"ctrl + alt + cmd - v : '/Users/Jo O'\''Neil/bin/taskvoice' toggle"#),
            "{odd}"
        );
        assert!(
            odd.contains(r#"hs.task.new("/Users/Jo O'Neil/bin/taskvoice", nil"#),
            "{odd}"
        );
        assert!(
            odd.contains(r#"{"shell_command": "'/Users/Jo O'\\''Neil/bin/taskvoice' toggle"}"#),
            "{odd}"
        );
        assert!(
            odd.contains(
                r#"command '"'\''/Users/Jo O'\''\\'\'''\''Neil/bin/taskvoice'\'' toggle"'"#
            ),
            "{odd}"
        );
    }
}
