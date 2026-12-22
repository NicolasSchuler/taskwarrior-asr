//! `taskvoice install shell [--shell SHELL]`: short aliases and the hook that records the Git
//! repository you are in as the last repository used, which project detection falls back to
//! outside a repository (hotkey captures, see [`crate::context`]).
//!
//! Every shell runs the same POSIX `sh` code ([`TRACK_REPO_SH`]) to write `last_repo`, so the
//! state-directory lookup lives once: `TASKVOICE_STATE_DIR`, then `$XDG_STATE_HOME/taskvoice`,
//! then `~/.local/state/taskvoice`, as in [`crate::config::state_dir`].

use clap::ValueEnum;

/// The shells `install shell --shell` prints a ready setup for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellKind {
    Zsh,
    Bash,
    Fish,
    /// Nushell.
    Nu,
}

/// Writes the Git top level of the current directory to `last_repo` in the state directory,
/// atomically and readable only by you. It uses double quotes only, so every shell can carry it
/// in single quotes.
const TRACK_REPO_SH: &str = r#"root=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
d="${TASKVOICE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/taskvoice}"
umask 077 && mkdir -p "$d" && printf "%s\n" "$root" > "$d/.last_repo.tmp.$$" && mv -f "$d/.last_repo.tmp.$$" "$d/last_repo""#;

/// The aliases, as (name, command). Each is defined only where no command of that name exists
/// yet: `tv` is also the television fuzzy finder's command, for example.
const ALIASES: [(&str, &str); 7] = [
    ("tv", "taskvoice"),
    ("tvt", "taskvoice text"),
    ("tvd", "taskvoice today"),
    ("tvn", "taskvoice note"),
    ("tva", "taskvoice ask"),
    ("tvf", "taskvoice findings"),
    ("tvu", "taskvoice undo"),
];

const REMINDER: &str = "taskvoice status --oneline --cooldown 60m";

/// `TRACK_REPO_SH` indented for the body of a function.
fn body(indent: &str) -> String {
    TRACK_REPO_SH
        .lines()
        .map(|line| format!("{indent}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Aliases for zsh and bash, each only when the name is still free.
fn posix_aliases() -> String {
    let mut out = String::from(
        "_taskvoice_alias() { command -v \"$1\" >/dev/null 2>&1 || alias \"$1=$2\"; }\n",
    );
    for (name, command) in ALIASES {
        out.push_str(&format!("_taskvoice_alias {name} '{command}'\n"));
    }
    out.push_str("unset -f _taskvoice_alias\n");
    out
}

/// The `install shell` text: without `shell`, the zsh/bash snippet to paste with the hook left
/// to register by hand; with it, a setup for that shell that is active as soon as it is loaded.
pub(crate) fn shell_snippet(shell: Option<ShellKind>) -> String {
    match shell {
        None => generic(),
        Some(ShellKind::Zsh) => zsh(),
        Some(ShellKind::Bash) => bash(),
        Some(ShellKind::Fish) => fish(),
        Some(ShellKind::Nu) => nu(),
    }
}

fn function_posix() -> String {
    format!(
        "_taskvoice_track_repo() {{\n  (\n{}\n  )\n  # Optional reminder when you enter a repository, at most once an hour (remove the #):\n  # {REMINDER}\n}}\n",
        body("    ")
    )
}

fn generic() -> String {
    format!(
        "# taskvoice shell helpers (zsh / bash): paste into ~/.zshrc or ~/.bashrc, then register\n\
         # the repo-tracking hook as described at the end. For a version that is ready as it is\n\
         # (also for fish and nushell), run `taskvoice install shell --shell zsh|bash|fish|nu`.\n\
         \n\
         # Short aliases, each defined only when no command of that name exists yet.\n\
         {aliases}\
         \n\
         # Keep the last Git repository you were in up to date as you cd (used by global hotkeys\n\
         # running `taskvoice toggle` outside a terminal).\n\
         {function}\
         # The hook is defined above but not yet registered. To register it, uncomment the line\n\
         # for your shell below (delete the leading `#   `), or append that line to your rc file:\n\
         # zsh (~/.zshrc):\n\
         #   autoload -Uz add-zsh-hook && add-zsh-hook chpwd _taskvoice_track_repo\n\
         # bash (~/.bashrc):\n\
         #   PROMPT_COMMAND=\"_taskvoice_track_repo;${{PROMPT_COMMAND:-}}\"\n",
        aliases = posix_aliases(),
        function = function_posix(),
    )
}

fn zsh() -> String {
    format!(
        "# taskvoice for zsh. Add this line to ~/.zshrc (or paste this text there):\n\
         #   eval \"$(taskvoice install shell --shell zsh)\"\n\
         \n\
         # Short aliases, each defined only when no command of that name exists yet.\n\
         {aliases}\
         \n\
         # Record the Git repository you are in as the last one used, for hotkey captures.\n\
         {function}\
         autoload -Uz add-zsh-hook\n\
         add-zsh-hook chpwd _taskvoice_track_repo\n\
         _taskvoice_track_repo\n",
        aliases = posix_aliases(),
        function = function_posix(),
    )
}

fn bash() -> String {
    format!(
        "# taskvoice for bash. Add this line to ~/.bashrc (or paste this text there):\n\
         #   eval \"$(taskvoice install shell --shell bash)\"\n\
         \n\
         # Short aliases, each defined only when no command of that name exists yet.\n\
         {aliases}\
         \n\
         # Record the Git repository you are in as the last one used, for hotkey captures. It\n\
         # runs before each prompt and does nothing until the directory changes.\n\
         _taskvoice_track_repo() {{\n\
         \x20 [[ \"$PWD\" == \"${{_taskvoice_last_pwd-}}\" ]] && return 0\n\
         \x20 _taskvoice_last_pwd=$PWD\n\
         \x20 (\n{body}\n  )\n\
         \x20 # Optional reminder when you enter a repository, at most once an hour (remove the #):\n\
         \x20 # {REMINDER}\n\
         }}\n\
         [[ \"${{PROMPT_COMMAND[*]-}}\" == *_taskvoice_track_repo* ]] ||\n\
         \x20 PROMPT_COMMAND=\"_taskvoice_track_repo${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}\"\n",
        aliases = posix_aliases(),
        body = body("    "),
    )
}

fn fish() -> String {
    let mut aliases = String::new();
    for (name, command) in ALIASES {
        aliases.push_str(&format!("type -q {name}; or alias {name} '{command}'\n"));
    }
    format!(
        "# taskvoice for fish. Add this line to ~/.config/fish/config.fish:\n\
         #   taskvoice install shell --shell fish | source\n\
         \n\
         # Short aliases, each defined only when no command of that name exists yet.\n\
         {aliases}\
         \n\
         # Record the Git repository you are in as the last one used, for hotkey captures.\n\
         function _taskvoice_track_repo --on-variable PWD\n\
         \x20   command sh -c '{TRACK_REPO_SH}'\n\
         \x20   # Optional reminder when you enter a repository, at most once an hour (remove the #):\n\
         \x20   # {REMINDER}\n\
         end\n\
         _taskvoice_track_repo\n"
    )
}

fn nu() -> String {
    let mut aliases = String::new();
    for (name, command) in ALIASES.iter().skip(1) {
        aliases.push_str(&format!("alias {name} = {command}\n"));
    }
    format!(
        "# taskvoice for nushell (hook form from the nushell book; not tested here). Save it where\n\
         # nushell loads files at startup:\n\
         #   mkdir ($nu.user-autoload-dirs | first)\n\
         #   taskvoice install shell --shell nu | save --force ($nu.user-autoload-dirs | first | path join taskvoice.nu)\n\
         # (or paste this text into your config.nu).\n\
         \n\
         # Short aliases. `tv` is left out: nushell cannot skip an alias whose name is taken, and\n\
         # `tv` is also the television fuzzy finder's command.\n\
         {aliases}\
         \n\
         # Record the Git repository you are in as the last one used, for hotkey captures.\n\
         # Optional reminder when you enter a repository, at most once an hour: add\n\
         #   ; {REMINDER}\n\
         # after the `^sh -c '...'` inside the hook.\n\
         $env.config = ($env.config | upsert hooks.env_change.PWD {{|config|\n\
         \x20   let hook = {{|before, after| ^sh -c '{TRACK_REPO_SH}' }}\n\
         \x20   let val = ($config | get -o hooks.env_change.PWD)\n\
         \x20   if $val == null {{ [$hook] }} else {{ $val | append $hook }}\n\
         }})\n\
         ^sh -c '{TRACK_REPO_SH}'\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_body_fits_in_single_quotes() {
        assert!(!TRACK_REPO_SH.contains('\''));
    }

    #[test]
    fn every_ready_setup_registers_its_hook_and_skips_taken_alias_names() {
        let zsh = shell_snippet(Some(ShellKind::Zsh));
        assert!(
            zsh.contains("\nadd-zsh-hook chpwd _taskvoice_track_repo\n"),
            "{zsh}"
        );
        assert!(
            zsh.contains("command -v \"$1\" >/dev/null 2>&1 || alias"),
            "{zsh}"
        );
        let bash = shell_snippet(Some(ShellKind::Bash));
        assert!(
            bash.contains(
                "PROMPT_COMMAND=\"_taskvoice_track_repo${PROMPT_COMMAND:+;$PROMPT_COMMAND}\""
            ),
            "{bash}"
        );
        let fish = shell_snippet(Some(ShellKind::Fish));
        assert!(
            fish.contains("function _taskvoice_track_repo --on-variable PWD"),
            "{fish}"
        );
        assert!(
            fish.contains("type -q tv; or alias tv 'taskvoice'"),
            "{fish}"
        );
        let nu = shell_snippet(Some(ShellKind::Nu));
        assert!(nu.contains("upsert hooks.env_change.PWD {|config|"), "{nu}");
        assert!(!nu.contains("alias tv ="), "{nu}");
        assert!(nu.contains("alias tvt = taskvoice text"), "{nu}");
        // The generic text still leaves registration to the user.
        let generic = shell_snippet(None);
        assert!(
            generic.contains(
                "#   autoload -Uz add-zsh-hook && add-zsh-hook chpwd _taskvoice_track_repo"
            )
        );
        assert!(
            generic.contains("#   PROMPT_COMMAND=\"_taskvoice_track_repo;${PROMPT_COMMAND:-}\"")
        );
        for text in [&zsh, &bash, &fish, &nu, &generic] {
            assert!(text.contains(REMINDER), "{text}");
            assert!(text.contains("TASKVOICE_STATE_DIR"), "{text}");
        }
    }
}
