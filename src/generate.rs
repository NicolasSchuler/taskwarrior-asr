//! `taskvoice completions` and `taskvoice man`: shell completion scripts and man pages generated
//! from the clap definition in [`crate::cli`], so they cannot drift from the real flags.
//!
//! Nothing generated is committed. Release builds run both commands on the built binary
//! (`scripts/release-assets.sh`) and ship the output in the tarballs, `.deb` and `.rpm`
//! packages and the Homebrew formula; the Nix package runs them at build time. Both commands
//! run before the config is loaded, so they work without a config file and never touch the
//! state directory.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::CommandFactory;
use clap_complete::Shell;
use clap_mangen::Man;

use crate::cli::{self, Cli};

const BIN_NAME: &str = "taskvoice";

/// The command tree man pages describe: the real [`Cli`] without clap's `help` subcommand
/// (`--help` covers it), with a one-line `about` for the NAME section (the full text goes to
/// DESCRIPTION), with every subcommand's binary name set, so the page for `meeting list` is
/// named `taskvoice-meeting-list`, and with each page listing the global options of its command
/// only ([`cli::with_help_layout`]).
fn man_command() -> clap::Command {
    let cli = Cli::command();
    let description = cli
        .get_long_about()
        .or(cli.get_about())
        .cloned()
        .unwrap_or_default();
    cli::with_help_layout(
        cli.about(env!("CARGO_PKG_DESCRIPTION"))
            .long_about(description)
            .bin_name(BIN_NAME)
            .disable_help_subcommand(true),
    )
}

/// The man page of `cmd`. Every page names taskvoice and its version as the source (clap_mangen
/// would name the subcommand), and the date is given as an explicit empty argument: an omitted
/// one would shift the source into the date field.
fn man_page(cmd: clap::Command) -> Man {
    Man::new(cmd)
        .date("\"\"")
        .source(concat!("taskvoice ", env!("CARGO_PKG_VERSION")))
}

/// The command tree completions describe: the real [`Cli`] without hidden subcommands. clap's
/// completion generators list hidden subcommands too, and the internal hotkey worker must not
/// be offered on Tab. clap cannot remove a subcommand, so the root is rebuilt from
/// the parts completions use: its arguments (global ones still propagate) and its visible
/// subcommands. Unlike `--help`, a command completes every global option it accepts, also
/// those [`cli::with_help_layout`] leaves out of its help.
fn completion_command() -> clap::Command {
    let cli = Cli::command();
    clap::Command::new(BIN_NAME)
        .version(env!("CARGO_PKG_VERSION"))
        .propagate_version(cli.is_propagate_version_set())
        .args(cli.get_arguments().cloned())
        .subcommands(
            cli.get_subcommands()
                .filter(|sub| !sub.is_hide_set())
                .cloned(),
        )
        .disable_help_subcommand(true)
}

/// Print the completion script for `shell` on stdout.
pub(crate) fn print_completions(shell: Shell) -> anyhow::Result<()> {
    // Rendered into memory first: clap_complete panics when its writer fails (for example a
    // closed pipe), and a write error should be an ordinary error instead.
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut completion_command(), BIN_NAME, &mut script);
    io::stdout().lock().write_all(&script)?;
    Ok(())
}

/// Print taskvoice(1) on stdout, or with `dir`, write one page per visible command into it.
pub(crate) fn run_man(dir: Option<&Path>) -> anyhow::Result<()> {
    match dir {
        None => {
            let mut page = Vec::new();
            man_page(man_command()).render(&mut page)?;
            io::stdout().lock().write_all(&page)?;
        }
        Some(dir) => {
            let written = write_man_pages(dir)?;
            writeln!(
                io::stdout().lock(),
                "Wrote {} man pages to {}",
                written.len(),
                dir.display()
            )?;
        }
    }
    Ok(())
}

/// Write `taskvoice.1` and one page per visible subcommand, at any depth, into `dir` (created
/// if missing), and return their paths. Hidden commands (the hotkey worker) get no page.
fn write_man_pages(dir: &Path) -> io::Result<Vec<PathBuf>> {
    fn write(cmd: &clap::Command, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        out.push(man_page(cmd.clone()).generate_to(dir)?);
        for sub in cmd.get_subcommands().filter(|sub| !sub.is_hide_set()) {
            write(sub, dir, out)?;
        }
        Ok(())
    }
    fs::create_dir_all(dir)?;
    let mut written = Vec::new();
    write(&man_command(), dir, &mut written)?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn man_pages_cover_every_visible_command_and_nothing_hidden() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("man1");
        let written = write_man_pages(&dir).unwrap();
        let names: Vec<String> = written
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        for expected in [
            "taskvoice.1",
            "taskvoice-record.1",
            "taskvoice-meeting.1",
            "taskvoice-meeting-list.1",
            "taskvoice-completions.1",
            "taskvoice-man.1",
        ] {
            assert!(names.iter().any(|n| n == expected), "{expected}: {names:?}");
        }
        assert!(
            !names
                .iter()
                .any(|n| n.contains("capture-worker") || n.contains("help")),
            "{names:?}"
        );
        // One page per visible command: every page on disk was reported, and vice versa.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), names.len());
    }

    #[test]
    fn completions_describe_the_real_cli_minus_hidden_commands() {
        let mut full = Cli::command();
        full.build();
        let mut completion = completion_command();
        completion.build();

        let visible = |cmd: &clap::Command| -> Vec<String> {
            cmd.get_subcommands()
                .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
                .map(|sub| sub.get_name().to_string())
                .collect()
        };
        let all = |cmd: &clap::Command| -> Vec<String> {
            cmd.get_subcommands()
                .map(|sub| sub.get_name().to_string())
                .filter(|name| name != "help")
                .collect()
        };
        let args = |cmd: &clap::Command| -> Vec<String> {
            let mut ids: Vec<String> = cmd
                .get_arguments()
                .map(|arg| arg.get_id().to_string())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(all(&completion), visible(&full));
        assert!(!all(&completion).iter().any(|name| name.starts_with('_')));
        assert_eq!(args(&completion), args(&full));
        for sub in completion.get_subcommands() {
            let original = full.find_subcommand(sub.get_name()).unwrap();
            assert_eq!(args(sub), args(original), "{}", sub.get_name());
        }
    }
}
