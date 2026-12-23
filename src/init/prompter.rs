//! Questions and answers for `taskvoice init`. On a terminal, answers are read in raw mode, so
//! <kbd>Esc</kbd> goes back a question at once, <kbd>Ctrl</kbd>+<kbd>C</kbd> or
//! <kbd>Ctrl</kbd>+<kbd>D</kbd> cancels, and secret answers are not echoed. Otherwise (tests,
//! piped input) answers are read line by line, and a line holding only an Esc character goes
//! back. Every question returns `None` for "back".

use std::io::{self, BufRead, Write};

use unicode_width::UnicodeWidthStr;

use crate::ui::views::{wrap_prose, wrap_words};
use crate::ui::{sanitize_display_text, style};

/// Asks the wizard's questions on `out` and reads the answers from `input`.
pub struct Prompter<'a> {
    pub input: &'a mut dyn BufRead,
    pub out: &'a mut dyn Write,
    /// Read answers from the terminal in raw mode (Esc goes back at once, secrets are hidden).
    /// Set only when stdin is a terminal; otherwise answers are read from `input`.
    pub terminal: bool,
    pub color: bool,
}

/// The error every way of cancelling the wizard ends in.
pub(crate) fn aborted() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "setup cancelled (no changes written)",
    )
}

/// One line read from the terminal: the answer, or Esc for "back".
enum Line {
    Text(String),
    Back,
}

impl Prompter<'_> {
    /// Columns for what the wizard prints: the terminal's, or no limit for piped output.
    fn columns(&self) -> usize {
        if self.terminal {
            crate::tty::size().map_or(80, |(cols, _)| usize::from(cols))
        } else {
            usize::MAX
        }
    }

    fn label(label: &str, default: &str) -> String {
        if default.is_empty() {
            format!("{label}: ")
        } else {
            format!("{label} [{}]: ", sanitize_display_text(default))
        }
    }

    fn read(&mut self, prompt: &str, hidden: bool) -> io::Result<Line> {
        write!(self.out, "{prompt}")?;
        self.out.flush()?;
        if self.terminal {
            return read_terminal_line(self.out, prompt, hidden);
        }
        let mut line = String::new();
        self.input.read_line(&mut line)?;
        if line.is_empty() || crate::shutdown::termination_requested() {
            return Err(aborted());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim() == "\u{1b}" {
            return Ok(Line::Back);
        }
        Ok(Line::Text(line.to_string()))
    }

    /// The answer, or `default` for a blank one; `None` for back. End of input cancels.
    pub fn ask(&mut self, label: &str, default: &str) -> io::Result<Option<String>> {
        let prompt = Self::label(label, default);
        Ok(match self.read(&prompt, false)? {
            Line::Text(line) => Some(answer_or_default(&line, default)),
            Line::Back => None,
        })
    }

    /// [`Prompter::ask`] for an answer that may be a secret: not echoed on a terminal.
    pub fn ask_secret(&mut self, label: &str, default: &str) -> io::Result<Option<String>> {
        let prompt = Self::label(label, default);
        Ok(match self.read(&prompt, true)? {
            Line::Text(line) => Some(answer_or_default(&line, default)),
            Line::Back => None,
        })
    }

    /// Ask until `parse` accepts the answer, saying what was wrong with each rejected one.
    pub fn ask_valid<T>(
        &mut self,
        label: &str,
        default: &str,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> io::Result<Option<T>> {
        loop {
            let Some(answer) = self.ask(label, default)? else {
                return Ok(None);
            };
            match parse(&answer) {
                Ok(value) => return Ok(Some(value)),
                Err(problem) => self.problem(&problem)?,
            }
        }
    }

    /// A yes/no question; a blank answer is `default_yes`. The label shows the default itself, as
    /// `[Y/n]` or `[y/N]`.
    pub fn confirm(&mut self, label: &str, default_yes: bool) -> io::Result<Option<bool>> {
        self.ask_valid(label, "", |answer| {
            match answer.trim().to_ascii_lowercase().as_str() {
                "" => Ok(default_yes),
                "y" | "yes" => Ok(true),
                "n" | "no" => Ok(false),
                other => Err(format!("answer y or n, not `{other}`")),
            }
        })
    }

    /// Show `options` as a numbered list and ask for a number; `default` is an index into
    /// `options`. Returns the chosen index.
    pub fn choose(
        &mut self,
        label: &str,
        options: &[String],
        default: usize,
    ) -> io::Result<Option<usize>> {
        for (i, option) in options.iter().enumerate() {
            self.say_option(i + 1, option)?;
        }
        let default = (default + 1).to_string();
        self.ask_valid(label, &default, |answer| {
            answer
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=options.len()).contains(n))
                .map(|n| n - 1)
                .ok_or_else(|| format!("enter a number from 1 to {}", options.len()))
        })
    }

    /// Print `text` as answer `number` of a list, later lines starting under the text.
    pub fn say_option(&mut self, number: usize, text: &str) -> io::Result<()> {
        let number = format!("   [{number}] ");
        self.say_after(&number, text)
    }

    /// Print `text` after `label`, wrapped at word boundaries to the terminal's width with later
    /// lines starting under the text.
    fn say_after(&mut self, label: &str, text: &str) -> io::Result<()> {
        let indent = label.width();
        let lines = match self.columns() {
            usize::MAX => vec![text.to_string()],
            columns => wrap_words(text, columns.saturating_sub(indent + 1).max(16)),
        };
        for (i, line) in lines.iter().enumerate() {
            if i == 0 {
                writeln!(self.out, "{label}{line}")?;
            } else {
                writeln!(self.out, "{:indent$}{line}", "")?;
            }
        }
        Ok(())
    }

    /// Print `text` indented and painted with `paint`, wrapped at word boundaries to the
    /// terminal's width (on a terminal; piped output keeps one line per message). A command in
    /// backquotes stays whole, so it can be copied.
    pub fn say(&mut self, text: &str, paint: fn(bool, &str) -> String) -> io::Result<()> {
        let text = wrap_prose(text, self.columns().saturating_sub(4).max(20), 0);
        for line in text.lines() {
            writeln!(self.out, "   {}", paint(self.color, line.trim_start()))?;
        }
        Ok(())
    }

    /// Print `label:  command`, with the command on a line of its own when both do not fit.
    pub fn say_command(&mut self, label: &str, command: &str) -> io::Result<()> {
        let painted = style::cyan(self.color, command);
        if label.width() + command.width() + 6 <= self.columns() {
            return writeln!(self.out, "   {label}:  {painted}");
        }
        self.say(&format!("{label}:"), plain)?;
        writeln!(self.out, "     {painted}")
    }

    /// Print a summary row: `name:` padded to a column, then `value`, wrapped like
    /// [`Self::say`] with later lines starting under the value.
    pub fn say_row(&mut self, name: &str, value: &str) -> io::Result<()> {
        // The value below its name when a column of its own would be too narrow.
        if self.columns() < 48 {
            self.say(&format!("{name}:"), plain)?;
            return self.say_after("     ", value);
        }
        self.say_after(&format!("   {:<16}", format!("{name}:")), value)
    }

    /// Say what was wrong with an answer.
    pub fn problem(&mut self, problem: &str) -> io::Result<()> {
        let mark = style::amber(self.color, "✗");
        self.say(&format!("{mark} {problem}"), plain)
    }
}

/// Text as it is, for [`Prompter::say`] with marks painted in already.
pub(crate) fn plain(_color: bool, text: &str) -> String {
    text.to_string()
}

pub(crate) fn answer_or_default(line: &str, default: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Read one line from the terminal in raw mode after `prompt` was printed at the start of a
/// line. Enter ends it, Esc means back, Backspace deletes a character, Ctrl+W a word and Ctrl+U
/// the line, and Ctrl+C or Ctrl+D cancels. Unless `hidden`, typed text is echoed, and a deletion
/// redraws the prompt and answer, so a long answer that wrapped stays correct.
fn read_terminal_line(out: &mut dyn Write, prompt: &str, hidden: bool) -> io::Result<Line> {
    use crate::tty;
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal;

    struct RawMode;
    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }

    let redraw = |out: &mut dyn Write, before: &str, after: &str| -> io::Result<()> {
        let width = tty::size()
            .map(|(cols, _)| usize::from(cols))
            .unwrap_or(80)
            .max(1);
        let rows_up = (prompt.width() + before.width()).saturating_sub(1) / width;
        write!(out, "\r")?;
        if rows_up > 0 {
            write!(out, "\x1b[{rows_up}A")?;
        }
        write!(out, "\x1b[J{prompt}{after}")?;
        out.flush()
    };

    terminal::enable_raw_mode()?;
    let raw_mode = RawMode;
    let mut line = String::new();
    let outcome = loop {
        if crate::shutdown::termination_requested() {
            break Err(aborted());
        }
        if !tty::poll_event(std::time::Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = tty::read_event()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let before = line.clone();
        match key.code {
            KeyCode::Enter => break Ok(Line::Text(line)),
            KeyCode::Esc => break Ok(Line::Back),
            KeyCode::Char('c' | 'd') if ctrl => break Err(aborted()),
            KeyCode::Char('u') if ctrl => line.clear(),
            KeyCode::Char('w') if ctrl => {
                let kept = line.trim_end().len();
                let cut = line[..kept].rfind(' ').map_or(0, |i| i + 1);
                line.truncate(cut);
            }
            KeyCode::Backspace => {
                line.pop();
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                line.push(c);
                if !hidden {
                    write!(out, "{c}")?;
                    out.flush()?;
                }
                continue;
            }
            _ => continue,
        }
        if !hidden && before != line {
            redraw(out, &before, &line)?;
        }
    };
    drop(raw_mode);
    writeln!(out)?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn scripted(script: &str) -> (Cursor<Vec<u8>>, Vec<u8>) {
        (Cursor::new(script.as_bytes().to_vec()), Vec::new())
    }

    #[test]
    fn piped_answers_take_defaults_go_back_on_esc_and_cancel_at_the_end() {
        let (mut input, mut out) = scripted("  typed  \n\n\u{1b}\n");
        let mut p = Prompter {
            input: &mut input,
            out: &mut out,
            terminal: false,
            color: false,
        };
        assert_eq!(p.ask("Name", "x").unwrap().as_deref(), Some("typed"));
        assert_eq!(p.ask_secret("Key", "VAR").unwrap().as_deref(), Some("VAR"));
        assert_eq!(p.ask("Again", "").unwrap(), None);
        assert_eq!(
            p.ask("More", "").unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(shown, "Name [x]: Key [VAR]: Again: More: ");
    }

    #[test]
    fn a_yes_no_question_shows_its_default_once_and_takes_it_on_enter() {
        let (mut input, mut out) = scripted("\n\nmaybe\nNO\n");
        let mut p = Prompter {
            input: &mut input,
            out: &mut out,
            terminal: false,
            color: false,
        };
        assert_eq!(p.confirm("Save? [Y/n]", true).unwrap(), Some(true));
        assert_eq!(p.confirm("Delete? [y/N]", false).unwrap(), Some(false));
        assert_eq!(p.confirm("Save? [Y/n]", true).unwrap(), Some(false));
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.starts_with("Save? [Y/n]: Delete? [y/N]: "), "{shown}");
        assert!(shown.contains("answer y or n, not `maybe`"), "{shown}");
    }

    #[test]
    fn choices_take_a_number_in_range_and_esc_goes_back() {
        let (mut input, mut out) = scripted("4\nzero\n2\n\n\u{1b}\n");
        let mut p = Prompter {
            input: &mut input,
            out: &mut out,
            terminal: false,
            color: false,
        };
        let options = ["one".to_string(), "two".into(), "three".into()];
        assert_eq!(p.choose("Choice", &options, 0).unwrap(), Some(1));
        assert_eq!(p.choose("Choice", &options, 2).unwrap(), Some(2));
        assert_eq!(p.choose("Choice", &options, 0).unwrap(), None);
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(
            shown.matches("enter a number from 1 to 3").count(),
            2,
            "{shown}"
        );
        assert!(shown.starts_with("   [1] one\n   [2] two\n   [3] three\nChoice [1]: "));
    }
}
