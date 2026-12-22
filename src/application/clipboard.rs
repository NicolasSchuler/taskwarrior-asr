//! The clipboard for `--clipboard`: read once when a capture starts, through the platform's own
//! command (`pbpaste` on macOS; `wl-paste` under Wayland, else `xclip` or `xsel`), or the program
//! that `TASKVOICE_CLIPBOARD_COMMAND` names, run without arguments. Its text is cleaned like task
//! text and cut to [`MAX_CHARS`] characters, shown in Review and attached to the new tasks as
//! `clipboard: …` ([`annotation`]). The capture never sends it to a model, and errors never quote
//! it.

use crate::domain::clean_task_text;
use std::env;
use std::io::{self, Read};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// At most this many characters are kept; longer text is cut and ends with `…`.
pub(crate) const MAX_CHARS: usize = 2000;
/// At most this many bytes are read from the command.
const MAX_BYTES: u64 = 64 * 1024;
/// How long the command may take.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The variable naming a program that prints the clipboard, instead of the platform's command.
const COMMAND_VAR: &str = "TASKVOICE_CLIPBOARD_COMMAND";

/// Why the clipboard could not be read. None of the messages quote the clipboard.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClipboardError {
    #[error(
        "no command to read the clipboard was found (looked for {0}); install one, or set {COMMAND_VAR} to a program that prints the clipboard"
    )]
    NoCommand(&'static str),
    #[error("could not run `{program}` to read the clipboard: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("`{program}` could not read the clipboard ({status})")]
    Failed { program: String, status: String },
    #[error("`{program}` did not return the clipboard within {} seconds", TIMEOUT.as_secs())]
    TimedOut { program: String },
    #[error("the clipboard holds no text to attach (leave out --clipboard)")]
    Empty,
}

/// Prefix of the clipboard annotation on each new task.
pub(crate) const PREFIX: &str = "clipboard: ";

/// The annotation the clipboard `text` becomes on each new task.
pub(crate) fn annotation(text: &str) -> String {
    format!("{PREFIX}{text}")
}

/// The clipboard's text, cleaned and cut to [`MAX_CHARS`].
pub(crate) fn read() -> Result<String, ClipboardError> {
    tidy(&run(&commands()?)?)
}

/// One line of at most [`MAX_CHARS`] characters: escape sequences and other control characters
/// removed, and every run of whitespace (line breaks included) made one space.
fn tidy(raw: &[u8]) -> Result<String, ClipboardError> {
    let raw = String::from_utf8_lossy(raw);
    let text = clean_task_text(&raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return Err(ClipboardError::Empty);
    }
    if text.chars().count() <= MAX_CHARS {
        return Ok(text);
    }
    let mut cut: String = text.chars().take(MAX_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    Ok(cut)
}

/// The commands to try, in order: the one the variable names, else the platform's.
fn commands() -> Result<Vec<(String, &'static [&'static str])>, ClipboardError> {
    if let Some(program) = env::var_os(COMMAND_VAR).filter(|value| !value.is_empty()) {
        return Ok(vec![(program.to_string_lossy().into_owned(), &[])]);
    }
    const PBPASTE: (&str, &[&str]) = ("pbpaste", &[]);
    const WL_PASTE: (&str, &[&str]) = ("wl-paste", &["--no-newline", "--type", "text"]);
    const XCLIP: (&str, &[&str]) = ("xclip", &["-selection", "clipboard", "-o"]);
    const XSEL: (&str, &[&str]) = ("xsel", &["--clipboard", "--output"]);
    let found: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[PBPASTE]
    } else if env::var_os("WAYLAND_DISPLAY").is_some() {
        &[WL_PASTE, XCLIP, XSEL]
    } else {
        &[XCLIP, XSEL, WL_PASTE]
    };
    Ok(found
        .iter()
        .map(|(program, args)| (program.to_string(), *args))
        .collect())
}

/// What the first command that runs prints, up to [`MAX_BYTES`], within [`TIMEOUT`].
fn run(commands: &[(String, &'static [&'static str])]) -> Result<Vec<u8>, ClipboardError> {
    let looked_for = if cfg!(target_os = "macos") {
        "pbpaste"
    } else {
        "wl-paste, xclip and xsel"
    };
    for (program, args) in commands {
        let spawned = crate::process::without_taskvoice_variables(&mut Command::new(program))
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(err) if err.kind() == io::ErrorKind::NotFound && commands.len() > 1 => continue,
            Err(source) => {
                return Err(ClipboardError::Spawn {
                    program: program.clone(),
                    source,
                });
            }
        };
        return collect(child, program);
    }
    Err(ClipboardError::NoCommand(looked_for))
}

fn collect(mut child: Child, program: &str) -> Result<Vec<u8>, ClipboardError> {
    let deadline = Instant::now() + TIMEOUT;
    let timed_out = || ClipboardError::TimedOut {
        program: program.to_string(),
    };
    let stdout = child.stdout.take();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(stdout) = stdout {
            let _ = stdout.take(MAX_BYTES).read_to_end(&mut bytes);
        }
        let _ = sender.send(bytes);
    });
    let Ok(bytes) = receiver.recv_timeout(TIMEOUT) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(timed_out());
    };
    // Text longer than what is read is cut anyway: the command need not finish.
    if bytes.len() as u64 >= MAX_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(bytes);
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(bytes),
            Ok(Some(status)) => {
                return Err(ClipboardError::Failed {
                    program: program.to_string(),
                    status: status.to_string(),
                });
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(timed_out());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_becomes_one_clean_line() {
        assert_eq!(
            tidy(b"  see\r\n\thttps://example.org/a?b=1 \x1b[31mred\x1b[0m\x07 end\n").unwrap(),
            "see https://example.org/a?b=1 red end"
        );
        assert!(matches!(tidy(b" \n\t\x1b[0m "), Err(ClipboardError::Empty)));
    }

    #[test]
    fn long_text_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_CHARS + 10);
        let cut = tidy(long.as_bytes()).unwrap();
        assert_eq!(cut.chars().count(), MAX_CHARS);
        assert!(cut.ends_with("é…"), "{cut}");
        let exact = "a".repeat(MAX_CHARS);
        assert_eq!(tidy(exact.as_bytes()).unwrap(), exact);
    }

    #[test]
    fn the_annotation_names_the_clipboard() {
        assert_eq!(annotation("see the PDF"), "clipboard: see the PDF");
    }
}
