//! Terminal overlays: Kitty (printed, or appended with `--apply`), tmux, Zellij and WezTerm
//! (printed). Each opens taskvoice in the directory of the pane it was started from, so the
//! capture goes to that pane's repository.
//!
//! Formats: Kitty from its shipped `kitty.conf` (0.51); tmux from `tmux(1)` `display-popup` (3.8);
//! Zellij from zellij.dev "keybindings-possible-actions" (`Run`) and the 0.46 default preset;
//! WezTerm from wezterm.org `SplitPane` and `SpawnCommand` (checked 2026-12-22).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::kitty_conf::{self, KittyMapping, read_mappings as read_kitty_mappings};
use crate::config::{display_path, home_dir};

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

/// How to make Kitty read a changed `kitty.conf`: it reloads on its own when the file existed at
/// its start (`auto_reload_config`, Kitty 0.42+); otherwise the reload key of this platform.
fn kitty_reload_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Kitty reloads the file by itself if it existed when Kitty started; otherwise press ctrl+cmd+, to reload"
    } else {
        "Kitty reloads the file by itself if it existed when Kitty started; otherwise press ctrl+shift+f5 to reload"
    }
}

/// taskvoice overlay keys older versions suggested that take one of Kitty's own shortcuts, with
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
                "{}:{} maps taskvoice to `{key}`, which is {lost}. To get it back, change `{key}` on that line to {to}; {}",
                display_path(&mapping.file),
                mapping.line,
                kitty_reload_hint()
            ))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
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
    message.push_str(&format!("\n  {}.", kitty_reload_hint()));
    Ok(message)
}

pub(super) fn kitty_conf_path() -> anyhow::Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("kitty/kitty.conf"));
    }
    Ok(home_dir()?.join(".config/kitty/kitty.conf"))
}

/// `taskvoice install tmux`: a popup over the current pane, opened in its directory.
pub(super) fn tmux_snippet() -> String {
    "\
# Add to ~/.tmux.conf, then run `tmux source-file ~/.tmux.conf`. prefix V opens a capture popup
# in the current pane's directory; it closes when taskvoice exits.
bind-key V display-popup -E -w 80% -h 70% -d '#{pane_current_path}' 'taskvoice --overlay'
# Optional: prefix A asks about the repository's tasks instead (remove the #).
#bind-key A display-popup -E -w 80% -h 70% -d '#{pane_current_path}' 'taskvoice ask --overlay'
"
    .to_string()
}

/// `taskvoice install zellij`: a floating pane that closes when taskvoice exits.
pub(super) fn zellij_snippet() -> String {
    "\
// Add to the keybinds block of ~/.config/zellij/config.kdl (Alt d is free in the default preset).
// Alt d opens taskvoice in a floating pane that closes when it exits. Not tested: whether the
// pane starts in the focused pane's directory, which decides the repository it captures for.
keybinds {
    shared_except \"locked\" {
        bind \"Alt d\" {
            Run \"taskvoice\" \"--overlay\" {
                floating true
                close_on_exit true
            }
        }
    }
}
"
    .to_string()
}

/// `taskvoice install wezterm`: a split below the current pane, in its directory.
pub(super) fn wezterm_snippet() -> String {
    "\
-- Add to the keys in ~/.wezterm.lua (or ~/.config/wezterm/wezterm.lua). Ctrl+Shift+D opens
-- taskvoice in a split below the current pane; WezTerm starts it in that pane's directory when it
-- knows it (shell integration). Not tested with WezTerm.
local wezterm = require 'wezterm'
config.keys = config.keys or {}
table.insert(config.keys, {
  key = 'D',
  mods = 'CTRL|SHIFT',
  action = wezterm.action.SplitPane {
    direction = 'Down',
    size = { Percent = 50 },
    command = { args = { 'taskvoice', '--overlay' } },
  },
})
"
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::{InstallOptions, InstallTarget, run_install};

    #[test]
    fn install_snippets_contain_expected_commands() {
        let kitty = run_install(InstallTarget::Kitty, InstallOptions::default(), &[]).unwrap();
        assert!(kitty.contains("launch --type=overlay --cwd=current taskvoice --overlay"));
        assert!(
            kitty.contains("launch --type=overlay --cwd=current taskvoice --overlay --no-project")
        );
        assert!(kitty.contains("taskvoice ask --overlay"));

        let tmux = run_install(InstallTarget::Tmux, InstallOptions::default(), &[]).unwrap();
        assert!(
            tmux.contains(
                "display-popup -E -w 80% -h 70% -d '#{pane_current_path}' 'taskvoice --overlay'"
            ),
            "{tmux}"
        );
        let zellij = run_install(InstallTarget::Zellij, InstallOptions::default(), &[]).unwrap();
        assert!(
            zellij.contains("Run \"taskvoice\" \"--overlay\""),
            "{zellij}"
        );
        assert!(zellij.contains("close_on_exit true"), "{zellij}");
        let wezterm = run_install(InstallTarget::Wezterm, InstallOptions::default(), &[]).unwrap();
        assert!(
            wezterm.contains("args = { 'taskvoice', '--overlay' }"),
            "{wezterm}"
        );
        for text in [&kitty, &tmux, &zellij, &wezterm] {
            assert!(text.ends_with('\n'));
        }
    }

    /// The suggested keys moved off Kitty's paste (`ctrl+shift+v`) and background-opacity
    /// (`ctrl+shift+a`) shortcuts to keys Kitty leaves free.
    #[test]
    fn kitty_binding_text_uses_keys_kitty_leaves_free() {
        assert_eq!(
            run_install(InstallTarget::Kitty, InstallOptions::default(), &[]).unwrap(),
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
}
