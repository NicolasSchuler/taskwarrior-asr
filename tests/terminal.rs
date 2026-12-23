//! Exercise the real event and signal paths on a bounded pseudo-terminal.
#![cfg(unix)]
mod support;
use std::fs::{File, create_dir_all, write};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};
use support::wait::PATIENCE;
use support::{IsolatedEnv, task_installed};

/// The last line after leaving a capture that waits.
const STAYS_IN_THE_INBOX: &str =
    "Nothing was saved. It stays in the inbox: `taskvoice inbox --list`";

struct Terminal {
    master: Option<File>,
    child: Child,
    /// The child is a shell that started the program (see [`Terminal::launch_in_shell`]).
    in_shell: bool,
    /// Everything the program showed that a test read, for [`old_words`].
    shown: Vec<u8>,
}

/// Words taskvoice once used for one of its own things, each with its replacement (see
/// "Vocabulary" in CONTRIBUTING.md). Names of settings, flags and commands are not words here:
/// `asr.model`, `--stale-days`.
const OLD_WORDS: [(&str, &str); 16] = [
    ("LLM", "language model"),
    ("ASR", "speech server"),
    ("endpoint", "server"),
    ("speech-to-text", "speech server"),
    ("structured", "sorted into tasks"),
    ("structuring", "sorting into tasks"),
    ("committed", "saved"),
    ("uncommitted", "not saved"),
    ("Commit", "Save"),
    ("snoozed", "waiting"),
    ("deferred", "waiting"),
    ("cancel", "discard, leave or stop"),
    ("cancelled", "discarded, left or stopped"),
    ("stale", "untouched for N days"),
    ("TODO", "TASK"),
    ("proj:global", "no project"),
];

/// The old words in what a program showed, each with what to say instead.
fn old_words(shown: &[u8]) -> Vec<String> {
    let mut text = String::new();
    let shown = String::from_utf8_lossy(shown);
    let mut chars = shown.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            text.push(c);
            continue;
        }
        // A control sequence moves the cursor or sets a colour, so it ends a word or does not
        // touch it; only colours (`m`) stay inside one.
        if chars.next() == Some('[') {
            let end = chars.find(|c| ('@'..='~').contains(c));
            if end != Some('m') {
                text.push('\n');
            }
        }
    }
    let name = |c: char| c.is_alphanumeric() || "_-.:".contains(c);
    text.split(|c| !name(c))
        .map(|word| word.trim_matches(['.', ':']))
        .filter_map(|word| OLD_WORDS.iter().find(|(old, _)| *old == word))
        .map(|(old, new)| format!("`{old}`: say {new}"))
        .collect()
}

impl Terminal {
    fn launch(cmd: &mut Command) -> Self {
        Self::launch_with(cmd, true)
    }

    /// Run `cmd` on a new PTY. Unless `controlling`, the PTY is not the child's controlling
    /// terminal, so closing it sends no SIGHUP: the child only sees its input end.
    fn launch_with(cmd: &mut Command, controlling: bool) -> Self {
        Self::launch_sized(cmd, controlling, 80, 24)
    }

    /// [`Terminal::launch_with`] in a window of `cols` and `rows` from the start.
    fn launch_sized(cmd: &mut Command, controlling: bool, cols: u16, rows: u16) -> Self {
        // `openpty` returns inheritable descriptors. Marked close-on-exec under this lock, which
        // is also held while spawning, so no child (this one or another test's) keeps a master
        // open: closing it would then not hang up the terminal.
        static PTY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _pty_lock = PTY_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: both descriptors and window size are writable, remaining parameters are optional.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        support::assert_os_ok(result, "openpty");
        for fd in [master, slave] {
            // SAFETY: both descriptors were just returned by openpty and are open.
            let result = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            support::assert_os_ok(result, "fcntl(FD_CLOEXEC)");
        }
        // SAFETY: successful openpty gives ownership of two separate descriptors.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        cmd.env("TERM", "xterm-256color")
            // This PTY does not answer Kitty's keyboard protocol query.
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("TMUX")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: async-signal-safe calls that detach from the test runner's controlling
        // terminal and attach the child to our slave PTY so `/dev/tty` and `SIGWINCH`
        // refer to this PTY rather than the developer's terminal.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if controlling && libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        Self {
            master: Some(master),
            child,
            in_shell: false,
            shown: Vec::new(),
        }
    }

    /// Run `cmd` the way a terminal window does: started by a shell that owns the terminal. When
    /// the window closes, the shell exits with it, and macOS then revokes the terminal from the
    /// programs still using it. The reader reaches its end once every program started here has
    /// exited.
    fn launch_in_shell(cmd: &Command) -> (Self, std::io::PipeReader) {
        let (ended, held_open) = std::io::pipe().unwrap();
        let mut shell = Command::new("/bin/sh");
        // The second command keeps the shell from replacing itself with the first.
        shell.args(["-c", "\"$@\"; exit $?", "sh"]);
        shell.arg(cmd.get_program()).args(cmd.get_args());
        for (name, value) in cmd.get_envs() {
            match value {
                Some(value) => shell.env(name, value),
                None => shell.env_remove(name),
            };
        }
        if let Some(dir) = cmd.get_current_dir() {
            shell.current_dir(dir);
        }
        let fd = held_open.as_raw_fd();
        // SAFETY: fcntl is async-signal-safe, and the descriptor stays open until after spawn.
        unsafe {
            shell.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut term = Self::launch(&mut shell);
        term.in_shell = true;
        drop(held_open);
        (term, ended)
    }

    /// Resize the window, which tells the program with `SIGWINCH`.
    fn resize(&mut self, cols: u16, rows: u16) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: this is the test's own open PTY and a valid window size.
        let result = unsafe { libc::ioctl(self.master().as_raw_fd(), libc::TIOCSWINSZ, &size) };
        support::assert_os_ok(result, "ioctl(TIOCSWINSZ)");
    }

    fn master(&mut self) -> &mut File {
        self.master.as_mut().expect("master pty open")
    }

    fn wait_until(&mut self, needle: &str) -> String {
        let mut output = Vec::new();
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            let mut fd = libc::pollfd {
                fd: self.master().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll references a single live pollfd for the call.
            if unsafe { libc::poll(&mut fd, 1, 100) } <= 0 {
                continue;
            }
            let mut buf = [0; 4096];
            match self.master().read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    output.extend_from_slice(&buf[..n]);
                    self.shown.extend_from_slice(&buf[..n]);
                }
            }
            let frame = String::from_utf8_lossy(&output);
            if frame.contains(needle) {
                return frame.into_owned();
            }
        }
        panic!(
            "missing {needle:?} in {:?}",
            String::from_utf8_lossy(&output)
        );
    }

    /// Everything the program prints until it exits, with plain line ends.
    fn read_to_end(&mut self) -> String {
        let mut output = Vec::new();
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            let exited = self.child.try_wait().unwrap().is_some();
            let mut fd = libc::pollfd {
                fd: self.master().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll references a single live pollfd for the call.
            if unsafe { libc::poll(&mut fd, 1, 50) } <= 0 {
                if exited {
                    break;
                }
                continue;
            }
            let mut buf = [0; 4096];
            match self.master().read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    output.extend_from_slice(&buf[..n]);
                    self.shown.extend_from_slice(&buf[..n]);
                }
            }
        }
        String::from_utf8_lossy(&output).replace("\r\n", "\n")
    }

    /// Read until each of `needles` has appeared in what this call read, which it returns. One
    /// frame can arrive in several reads, so text after the first needle may come later.
    fn wait_until_all(&mut self, needles: &[&str]) -> String {
        let mut read = String::new();
        for needle in needles {
            if !read.contains(needle) {
                read.push_str(&self.wait_until(needle));
            }
        }
        read
    }

    /// Close the terminal, as closing its window or losing an SSH connection does.
    fn hang_up(&mut self) {
        drop(self.master.take());
    }

    /// The exit status once the child exits, or `None` if it is still running after `limit`.
    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let start = Instant::now();
        while start.elapsed() < limit {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            self.drain(Duration::from_millis(20));
        }
        self.child.try_wait().unwrap()
    }

    /// Read and drop pending PTY output for up to `wait` so macOS `ttyclose()` never blocks a
    /// session leader waiting for its controlling terminal buffer to empty on exit.
    fn drain(&mut self, wait: Duration) {
        let Some(master) = self.master.as_mut() else {
            std::thread::sleep(wait);
            return;
        };
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll references a single live pollfd for the call.
        let ready = unsafe { libc::poll(&mut fd, 1, wait.as_millis() as i32) };
        if ready > 0 && (fd.revents & libc::POLLIN) != 0 {
            let mut buf = [0; 4096];
            if let Ok(n) = master.read(&mut buf) {
                self.shown.extend_from_slice(&buf[..n]);
            }
        }
    }

    /// Whether the terminal is back in its normal line mode (echo and line editing), as it must
    /// be after the child exits.
    fn in_line_mode(&mut self) -> bool {
        // SAFETY: an all-zero termios is a valid out-parameter for tcgetattr.
        let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the master descriptor is open and `attrs` is writable for the call.
        let result = unsafe { libc::tcgetattr(self.master().as_raw_fd(), &mut attrs) };
        support::assert_os_ok(result, "tcgetattr");
        attrs.c_lflag & (libc::ICANON | libc::ECHO) == (libc::ICANON | libc::ECHO)
    }

    /// Everything the child writes until it exits, and its exit status.
    fn output_until_exit(&mut self) -> (ExitStatus, String) {
        let mut output = Vec::new();
        let start = Instant::now();
        let mut exited = None;
        loop {
            let mut fd = libc::pollfd {
                fd: self.master().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll references a single live pollfd for the call.
            if unsafe { libc::poll(&mut fd, 1, 20) } > 0 {
                let mut buf = [0; 4096];
                match self.master().read(&mut buf) {
                    Ok(n) if n > 0 => {
                        output.extend_from_slice(&buf[..n]);
                        self.shown.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    _ => {}
                }
            }
            // What the child wrote just before it exited may have arrived after the last read, so
            // the output is complete only when nothing is left once it is known to have exited.
            if let Some(status) = exited {
                return (status, String::from_utf8_lossy(&output).into_owned());
            }
            exited = self.child.try_wait().unwrap();
            assert!(
                start.elapsed() < PATIENCE,
                "child did not exit: {:?}",
                String::from_utf8_lossy(&output)
            );
        }
    }

    fn wait_exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            self.drain(Duration::from_millis(10));
            assert!(start.elapsed() < PATIENCE, "child did not exit");
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Close the master side before waiting so an exiting child cannot stall in `ttyclose()`.
        drop(self.master.take());
        if self.in_shell {
            // End what the shell started, too.
            // SAFETY: nothing reaps the shell before this, so its ID still names the process
            // group it leads.
            unsafe { libc::killpg(self.child.id() as i32, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Every screen a test here shows is also checked for words taskvoice no longer uses.
        if !std::thread::panicking() {
            assert_eq!(old_words(&self.shown), Vec::<String>::new());
        }
    }
}

fn review_in_editor(env: &IsolatedEnv, replacement: &str) -> (Terminal, std::path::PathBuf) {
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("review.items.json");
    write(&path, r#"{"items":[{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"}]}"#).unwrap();
    write(
        env.repo.join("editor.sh"),
        format!("cat > \"$1\" <<'END'\n{replacement}\nEND\n"),
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().arg("retry").env("VISUAL", "sh ./editor.sh"));
    term.wait_until("Draft two");
    term.master().write_all(b"E").unwrap();
    (term, path)
}

#[test]
fn review_commits_only_the_selected_edited_items_and_removes_the_draft() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let (mut term, path) = review_in_editor(
        &env,
        r#"{"items":[{"kind":"todo","description":"Edited first"},{"kind":"todo","description":"Edited second"}]}"#,
    );
    term.wait_until("Edited second");
    term.master().write_all(b"j \r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Edited first");
    assert!(!path.exists());
    assert_eq!(
        std::fs::read_dir(env.state_dir.join("tmp"))
            .unwrap()
            .count(),
        0
    );
    let history = std::fs::read_to_string(env.state_dir.join("history.jsonl")).unwrap();
    assert!(history.contains("Edited first") && !history.contains("Edited second"));
}

#[test]
fn cancelling_after_an_invalid_edit_keeps_the_draft_and_original_queue_entry() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let (mut term, path) = review_in_editor(&env, "[incomplete");
    term.wait_until("Edit error");
    term.master().write_all(b"\x03").unwrap();
    assert!(term.wait_exit().success());
    assert!(std::fs::read_to_string(path).unwrap().contains("Draft two"));
    let draft = std::fs::read_dir(env.state_dir.join("tmp"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(draft.path()).unwrap().trim(),
        "[incomplete"
    );
    assert!(env.export().is_empty());
    assert!(!env.state_dir.join("history.jsonl").exists());
}

/// A draft with a mistake says where and why, and the next `e` opens that same draft, so the
/// other edits in it are not lost. Changes made on the cards in between come back with `u`.
#[test]
fn a_draft_with_a_mistake_says_where_and_the_next_e_opens_it_again() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    // The first run rewords the first title and drops the last quote of the file's first
    // `kind`; the second puts that quote back, which only works on the same draft.
    write(
        env.repo.join("editor.sh"),
        r#"if [ -e fixing ]; then
  sed 's/^kind = "todo$/kind = "todo"/' "$1" > new
else
  touch fixing
  awk '/^kind/ && !n++ { sub(/"$/, "") } { sub(/Draft one/, "Draft one, reworded") } 1' "$1" > new
fi
cat new > "$1"
"#,
    )
    .unwrap();
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"}"#,
        "Draft two",
    );
    term.master().write_all(b"E").unwrap();
    let refused = term.wait_until_all(&["open your draft again", "Draft two"]);
    let kept: Vec<_> = std::fs::read_dir(env.state_dir.join("tmp"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let draft = std::fs::read_to_string(&kept[0]).unwrap();
    let line = 1 + draft
        .lines()
        .position(|line| line == "kind = \"todo")
        .unwrap();
    // The line's 8 characters up to the string, which is never closed.
    assert!(
        refused.contains(&format!("Edit error: line {line}, column ")),
        "{refused}"
    );
    assert!(refused.contains("string"), "{refused}");
    assert!(refused.contains("Draft two"), "{refused}");

    // Skip the first card, then open the draft again: it holds the first edit, not the skip.
    term.master().write_all(b" ").unwrap();
    term.wait_until("save 1 of 2");
    term.master().write_all(b"E").unwrap();
    term.wait_until_all(&["Your draft replaced the changes", "Draft one, reworded"]);
    assert!(!kept[0].exists());
    term.master().write_all(b"u").unwrap();
    term.wait_until("save 1 of 2");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["description"], "Draft two");
}

/// A draft saved empty changes nothing and is not opened again: the way out of a draft that is
/// not worth repairing.
#[test]
fn a_draft_saved_empty_leaves_the_cards_and_the_next_e_starts_over() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    write(
        env.repo.join("editor.sh"),
        "if [ -e emptied ]; then sed 's/Draft/Final/' \"$1\" > new; cat new > \"$1\"\n\
         elif [ -e broken ]; then : > \"$1\"; touch emptied\n\
         else echo '[broken' > \"$1\"; touch broken; fi\n",
    )
    .unwrap();
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Draft one"}"#,
        "Draft one",
    );
    term.master().write_all(b"E").unwrap();
    term.wait_until("Edit error: line 1, column ");
    term.master().write_all(b"E").unwrap();
    term.wait_until("The draft was empty, so nothing changed.");
    term.master().write_all(b"E").unwrap();
    term.wait_until("Final one");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["description"], "Final one");
    assert_eq!(
        std::fs::read_dir(env.state_dir.join("tmp"))
            .unwrap()
            .count(),
        0
    );
}

/// When the language model is down, Review still offers the raw words as one task and says what
/// happened and how to change it, and the receipt says the task holds them word for word.
#[test]
fn review_offers_the_raw_words_as_one_task_when_the_llm_is_unreachable() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut term = Terminal::launch(env.cmd().args(["text", "Email reviewers by Friday"]));
    term.wait_until("[s] keep in the inbox");
    term.master().write_all(b"\r").unwrap();
    let words = words_on(&term.wait_until("[Enter] save"));
    assert!(
        words.contains("Your words are here as one task, without a date: press e to change it."),
        "{words}"
    );
    term.master().write_all(b"\r").unwrap();
    let receipt = term.wait_until("saved word for word, without a date");
    assert!(!receipt.contains("fallback"), "{receipt:?}");
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Email reviewers by Friday");
    assert!(env.failed_captures().is_empty());
}

/// With the language model down, `s` keeps the words in `taskvoice inbox` (which sorts them into
/// tasks again), Esc discards them, and a closed terminal keeps them too.
#[test]
fn unstructured_words_can_be_saved_for_later_or_discarded() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut term = Terminal::launch(env.cmd().args(["text", "Email reviewers by Friday"]));
    let words = words_on(&term.wait_until("[s] keep in the inbox"));
    assert!(
        words.contains(&format!(
            "The language model is not reachable ({}). Your words are kept.",
            support::net::unreachable_addr()
        )) && words.contains("taskvoice doctor"),
        "{words}"
    );
    term.master().write_all(b"s").unwrap();
    let (status, output) = term.output_until_exit();
    assert_eq!(status.code(), Some(1), "{status}");
    // The user's own choice is confirmed, not reported as an error with options for `--yes`.
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let said = words_on(
        output
            .split("Kept in the inbox: ")
            .nth(1)
            .unwrap_or_default(),
    );
    assert!(
        said.starts_with("run `taskvoice inbox` once the model works."),
        "{output:?}"
    );
    assert!(
        said.contains("The language model is not reachable"),
        "{output:?}"
    );
    for unwanted in ["error:", "caused by:", "hint:", "--allow-fallback"] {
        assert!(!output.contains(unwanted), "{unwanted}: {output:?}");
    }
    assert_eq!(
        std::fs::read_to_string(&saved[0]).unwrap(),
        "Email reviewers by Friday"
    );
    assert_eq!(env.failed_meta(&saved[0])["stage"], "llm");
    assert!(env.export().is_empty());

    // The screen says that the words are kept, so Esc asks before it discards them, and any key
    // but `y` leaves them.
    let mut term = Terminal::launch(env.cmd().args(["text", "Book the room"]));
    term.wait_until("[s] keep in the inbox");
    term.master().write_all(b"\x1b").unwrap();
    term.wait_until("Discard your words? [y] yes");
    term.master().write_all(b"n").unwrap();
    term.wait_until("[s] keep in the inbox");
    term.master().write_all(b"q").unwrap();
    term.wait_until("Discard your words? [y] yes");
    term.master().write_all(b"y").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.failed_captures().len(), 1);

    let args = ["text", "Call the printer"];
    assert_ends_when_the_terminal_closes(&env, &args, "[s] keep in the inbox");
    // Each of the helper's three runs (two direct, one under a shell) kept the words.
    assert_eq!(env.failed_captures().len(), 4);
    assert!(env.export().is_empty());
}

/// When Taskwarrior refuses a capture after Review, the reviewed items are kept with their
/// transcript; `retry --list` names the file, the failed step and the words, and `retry`
/// reopens Review with the items and annotates them as the first attempt would have.
#[test]
fn a_capture_refused_after_review_is_kept_as_reviewed_items() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !task_installed() {
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let llm = runtime.block_on(async {
        let llm = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": r#"{"items":[{"kind":"todo","description":"Buy oat milk","project":null,"due":null,"priority":null,"tags":[]}]}"#}}]
            })))
            .mount(&llm)
            .await;
        llm
    });
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let refusing = env.task_rejecting(
        "Buy oat milk",
        "locked by policy",
        support::RejectOn::Stderr,
    );
    let mut term = Terminal::launch(env.cmd().env("TASKVOICE_TASK_BIN", &refusing).args([
        "--plain",
        "--no-notify",
        "text",
        "please buy oat milk",
    ]));
    term.wait_until("[Y/n/e]");
    term.master().write_all(b"y\n").unwrap();
    assert_eq!(term.wait_exit().code(), Some(1));
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(
        saved[0].to_string_lossy().ends_with(".items.json"),
        "{saved:?}"
    );
    assert_eq!(env.failed_meta(&saved[0])["stage"], "commit");
    let payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&saved[0]).unwrap()).unwrap();
    assert_eq!(payload["items"][0]["description"], "Buy oat milk");
    assert_eq!(payload["transcript"], "please buy oat milk");

    let name = saved[0].file_name().unwrap().to_string_lossy().into_owned();
    let listed = env
        .cmd()
        .args(["retry", "--list", "--json"])
        .output()
        .unwrap();
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed[0]["name"], name.as_str());
    assert_eq!(listed[0]["step"], "Taskwarrior refused it");
    assert_eq!(listed[0]["preview"], "please buy oat milk");
    let listed = env.cmd().args(["retry", "--list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains(&format!("[items] {name}  Taskwarrior refused it")),
        "{listed}"
    );
    assert!(listed.contains("\n      please buy oat milk\n"), "{listed}");

    let mut term = Terminal::launch(env.cmd().args(["--plain", "--no-notify", "retry"]));
    let frame = term.wait_until("[Y/n/e]");
    assert!(frame.contains("Buy oat milk"), "{frame}");
    assert!(frame.contains(&format!("Retrying {name}")), "{frame}");
    term.master().write_all(b"y\n").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Buy oat milk");
    let annotations = tasks[0]["annotations"].to_string();
    assert!(
        annotations.contains("transcript: please buy oat milk"),
        "{annotations}"
    );
    assert!(env.failed_captures().is_empty());
}

/// A retried capture that Taskwarrior refuses again after Review is kept as Review left it
/// (edited, without the item that was unselected) in place of the original, so the next retry
/// starts from those edits.
#[test]
fn a_retry_refused_after_edits_keeps_the_edited_items() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let refusing = env.task_rejecting(
        "Edited first",
        "locked by policy",
        support::RejectOn::Stderr,
    );
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let original = queue.join("review.items.json");
    write(&original, r#"{"items":[{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"}]}"#).unwrap();
    write(
        env.repo.join("editor.sh"),
        "cat > \"$1\" <<'END'\n{\"items\":[{\"kind\":\"todo\",\"description\":\"Edited first\"},{\"kind\":\"todo\",\"description\":\"Edited second\"}]}\nEND\n",
    )
    .unwrap();
    let mut term = Terminal::launch(
        env.cmd()
            .args(["--no-notify", "retry"])
            .env("VISUAL", "sh ./editor.sh")
            .env("TASKVOICE_TASK_BIN", &refusing),
    );
    term.wait_until("Draft two");
    term.master().write_all(b"E").unwrap();
    term.wait_until("Edited second");
    term.master().write_all(b"j \r").unwrap();
    assert_eq!(term.wait_exit().code(), Some(1));
    assert!(env.export().is_empty());
    assert!(
        !original.exists(),
        "the original stayed next to its edited copy"
    );
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&saved[0]).unwrap()).unwrap();
    let descriptions: Vec<&str> = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["description"].as_str().unwrap())
        .collect();
    assert_eq!(descriptions, ["Edited first"]);
    assert_eq!(env.failed_meta(&saved[0])["stage"], "commit");

    let retried = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(retried.status.success(), "{retried:?}");
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Edited first");
    assert!(env.failed_captures().is_empty());
}

#[test]
fn triage_raises_the_priority_reports_the_action_and_allows_undo() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    let mut term = Terminal::launch(env.cmd().args(["triage", "--stale-days", "0"]));
    term.wait_until("Revisit baseline");
    term.master().write_all(b"p").unwrap();
    // Another priority does not settle the task: its card stays until it is kept.
    let same = term.wait_until("Priority H: Revisit baseline");
    assert!(!same.contains("That was the last"), "{same}");
    term.master().write_all(b"p").unwrap();
    term.wait_until("Priority M: Revisit baseline");
    term.master().write_all(b"n").unwrap();
    // After the last task Triage waits on its end card instead of closing.
    term.wait_until("That was the last task.");
    term.master().write_all(b"\r").unwrap();
    // The closing line counts tasks, not key presses.
    term.wait_until("1 with a new priority");
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["priority"], "M");
    let undo = env
        .cmd()
        .args(["undo", "--json", "--yes"])
        .output()
        .unwrap();
    assert!(undo.status.success(), "{undo:?}");
    assert_eq!(env.export()[0]["priority"], "H");
}

/// The line Triage leaves behind says what became of the tasks: one whose change was undone and
/// which was then kept counts as kept, and leaving at once leaves no line.
#[test]
fn triage_sums_up_what_is_left_after_an_undo() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    let args = ["triage", "--stale-days", "0"];
    let mut term = Terminal::launch(env.cmd().args(args));
    term.wait_until("Revisit baseline");
    term.master().write_all(b"p").unwrap();
    term.wait_until("Priority H: Revisit baseline");
    term.master().write_all(b"u").unwrap();
    term.wait_until("Undone, old priority: Revisit baseline");
    term.master().write_all(b"\r").unwrap();
    term.wait_until("That was the last task.");
    term.master().write_all(b"\r").unwrap();
    let (status, left) = term.output_until_exit();
    assert!(status.success());
    assert!(left.contains("Triage: 1 kept"), "{left:?}");

    let mut term = Terminal::launch(env.cmd().args(args));
    term.wait_until("Revisit baseline");
    term.master().write_all(b"\x03").unwrap();
    let (status, left) = term.output_until_exit();
    assert!(status.success());
    assert!(!left.contains("Triage: "), "{left:?}");
}

/// Today groups its tasks by their due dates, whatever their urgency. `G` goes to the last one,
/// and a task that waits until after it is due says so.
#[test]
fn today_goes_to_the_last_task_and_warns_about_a_wait_past_its_due_date() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let last = "Send the review";
    for (due, priority, description) in [
        ("due:today+3d", "priority:H", last),
        ("due:today+2d", "priority:M", "Second to none"),
        ("due:today-2d", "priority:L", "First of all"),
    ] {
        env.task(&["add", "project:paper.ablation", due, priority, description]);
    }
    let mut term = Terminal::launch(env.cmd().arg("today"));
    let shown = term.wait_until("[q] quit");
    let at = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("no {text:?} in {shown:?}"))
    };
    let order = [
        "Overdue",
        "First of all",
        "Next 7 days",
        "Second to none",
        last,
    ];
    assert!(order.map(at).is_sorted(), "{shown:?}");
    term.master().write_all(b"Gw").unwrap();
    let waits = term.wait_until("after its due date");
    assert!(waits.contains("Waits until "), "{waits:?}");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    for task in env.export() {
        assert_eq!(
            task["wait"].is_string(),
            task["description"] == last,
            "{task}"
        );
    }
}

/// `x` asks in place of the key hints and names the task. Esc keeps it; `y` deletes it and
/// selects the task that took its place, which the next key acts on.
#[test]
fn deleting_in_today_names_the_task_and_selects_the_next_one() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    for description in ["Alpha", "Beta", "Gamma"] {
        env.task(&["add", "project:paper.ablation", "due:today+2d", description]);
    }
    env.task(&["add", "project:paper.ablation", "Undated"]);
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Undated");
    term.master().write_all(b"jx").unwrap();
    term.wait_until("Delete #2 Beta? [y] yes · [Esc] keep it");
    term.master().write_all(b"\x1b").unwrap();
    term.wait_until("Kept");
    term.master().write_all(b"xy").unwrap();
    term.wait_until("Deleted: Beta · [u] undo");
    term.master().write_all(b"d").unwrap();
    term.wait_until("Done: Gamma · [u] undo");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    let mut left: Vec<_> = env
        .export()
        .iter()
        .map(|t| format!("{} {}", t["description"], t["status"]).replace('"', ""))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "Alpha pending",
            "Beta deleted",
            "Gamma completed",
            "Undated pending"
        ]
    );
}

/// The `done` picker lists matches by their own number, and that number is the answer: it never
/// means a row of the list. Another number, or an Esc typed before Enter, completes nothing.
#[test]
fn the_done_picker_takes_the_number_of_the_task_itself() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Unrelated"]);
    for n in 2..=11 {
        env.task(&["add", "project:paper.ablation", &format!("Send draft {n}")]);
    }
    let answer = |typed: &str| {
        let mut term = Terminal::launch(env.cmd().args(["done", "draft"]));
        let shown = term.wait_until("(Enter for none): ");
        assert!(shown.contains("  #2  Send draft 2"), "{shown}");
        assert!(shown.contains("… and 2 more"), "{shown}");
        assert!(!shown.contains("[1]"), "{shown}");
        term.master().write_all(typed.as_bytes()).unwrap();
        term.output_until_exit()
    };
    let done = || -> Vec<String> {
        env.export()
            .iter()
            .filter(|t| t["status"] == "completed")
            .map(|t| t["description"].as_str().unwrap().to_owned())
            .collect()
    };

    let (status, output) = answer("1\n");
    assert_eq!(status.code(), Some(1), "{output}");
    assert!(output.contains("nothing was completed"), "{output}");
    for cancel in ["\n", "\u{1b}\n"] {
        let (status, output) = answer(cancel);
        assert!(status.success(), "{output}");
        assert!(output.contains("Nothing was completed."), "{output}");
    }
    assert!(done().is_empty(), "{:?}", done());

    let (status, output) = answer("3\n");
    assert!(status.success(), "{output}");
    assert_eq!(done(), ["Send draft 3"]);
}

/// A match beyond the ones listed can still be named, with `#` too.
#[test]
fn the_done_picker_takes_a_match_it_did_not_list() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    for n in 1..=9 {
        env.task(&["add", "project:paper.ablation", &format!("Send draft {n}")]);
    }
    let mut term = Terminal::launch(env.cmd().args(["done", "draft"]));
    let shown = term.wait_until("(Enter for none): ");
    let hidden = (1..=9)
        .find(|n| !shown.contains(&format!("  #{n}  ")))
        .unwrap();
    term.master()
        .write_all(format!("#{hidden}\n").as_bytes())
        .unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output}");
    let tasks = env.export();
    let done: Vec<_> = tasks
        .iter()
        .filter(|t| t["status"] == "completed")
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["description"], format!("Send draft {hidden}"));
}

/// After an action the status line names the task and offers `u`; `u`
/// takes back that change and not one another terminal recorded since, which stays for
/// `taskvoice undo`.
#[test]
fn undo_in_today_reverts_its_own_change_and_not_a_later_one_from_another_terminal() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "priority:H", "Send draft"]);
    env.task(&["add", "project:paper.ablation", "Book room"]);
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Book room");
    term.master().write_all(b"d").unwrap();
    term.wait_until("Done: Send draft · [u] undo");
    let elsewhere = env.cmd().args(["done", "Book", "room"]).output().unwrap();
    assert!(elsewhere.status.success(), "{elsewhere:?}");
    term.master().write_all(b"u").unwrap();
    term.wait_until("Undone, open again: Send draft");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    let status = |description: &str| {
        env.export()
            .into_iter()
            .find(|t| t["description"] == description)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status("Send draft"), "pending");
    assert_eq!(status("Book room"), "completed");
    let undo = env
        .cmd()
        .args(["undo", "--json", "--yes"])
        .output()
        .unwrap();
    assert!(undo.status.success(), "{undo:?}");
    assert_eq!(status("Book room"), "pending");
}

/// A note is typed on the screen itself; Esc cancels the prompt and leaves the screen
/// open, Enter saves the note.
#[test]
fn esc_in_the_note_prompt_cancels_the_note_and_keeps_today_open() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Send draft"]);
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Send draft");
    term.master().write_all(b"aq never saved").unwrap();
    term.wait_until("never saved");
    term.master().write_all(b"\x1b").unwrap();
    term.wait_until("No note added.");
    term.master().write_all(b"aChecked with Ana\r").unwrap();
    term.wait_until("Note added: Send draft");
    // Enter now opens the details, which show the note.
    term.master().write_all(b"\r").unwrap();
    term.wait_until("Checked with Ana");
    term.master().write_all(b"?").unwrap();
    let help = term.wait_until("any key to close");
    assert!(help.contains("Today · keys"), "{help}");
    // The next key only closes the overlay.
    term.master().write_all(b"q").unwrap();
    term.wait_until("Send draft");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    let task = &env.export()[0];
    assert_eq!(task["status"], "pending");
    let notes = task["annotations"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{task}");
    assert_eq!(notes[0]["description"], "Checked with Ana");
}

#[test]
fn termination_at_plain_review_preserves_the_saved_capture() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("plain.items.json");
    write(
        &path,
        r#"{"items":[{"kind":"todo","description":"Email the reviewers"}]}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "retry"]));
    let frame = term.wait_until("[Y/n/e]");
    assert!(frame.contains("Proposed 1 item:"), "{frame}");
    // SAFETY: signal only our unreaped child.
    let result = unsafe { libc::kill(term.child.id() as i32, libc::SIGTERM) };
    support::assert_os_ok(result, "kill");
    // The prompt notices the signal by itself; no key is sent, since a key that arrived before
    // the signal was handled would answer the prompt.
    assert_eq!(term.wait_exit().code(), Some(1));
    assert!(path.exists());
    assert!(env.export().is_empty());
}

#[test]
fn a_long_today_list_keeps_its_selection_visible_and_completion_adds_no_note() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    for i in 1..=16 {
        env.task(&[
            "add",
            "project:paper.ablation",
            &format!("Task {i:02} {}", "long text ".repeat(9)),
        ]);
    }
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Task 01");
    term.master().write_all(b"k").unwrap();
    term.wait_until("Task 16");
    term.master().write_all(b"d").unwrap();
    term.wait_until("Task 15");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    let done: Vec<_> = tasks
        .iter()
        .filter(|t| t["status"] == "completed")
        .collect();
    assert_eq!(done.len(), 1);
    assert!(
        done[0]["description"]
            .as_str()
            .unwrap()
            .starts_with("Task 16")
    );
    assert!(done[0].get("annotations").is_none());
}

#[test]
fn cancel_after_review_while_waiting_for_the_history_lock() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("locked.items.json");
    write(
        &path,
        r#"{"items":[{"kind":"todo","description":"never commit after cancellation"}]}"#,
    )
    .unwrap();
    let guard = File::create(env.state_dir.join("history.lock")).unwrap();
    guard.lock().unwrap();
    let mut term = Terminal::launch(env.cmd().args(["retry", "--yes", "--json"]));
    let claimed = queue.join("locked.items.json.committing");
    support::wait::wait_until("retry to claim the saved capture", || claimed.exists());
    // SAFETY: this PID belongs to our unreaped child.
    let result = unsafe { libc::kill(term.child.id() as i32, libc::SIGTERM) };
    support::assert_os_ok(result, "kill");
    // The wait for the lock notices the signal by itself. The lock stays held until the command
    // has ended, so nothing can have been committed after the signal.
    assert_eq!(term.wait_exit().code(), Some(1));
    drop(guard);
    assert!(env.export().is_empty());
    assert!(path.exists());
}

#[test]
fn shrinking_the_terminal_prevents_completing_a_hidden_task() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Visible before resize"]);
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Visible before resize");
    term.resize(48, 4);
    term.wait_until("Enlarge terminal to act");
    term.master().write_all(b"dq").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["status"], "pending");
}

/// An interactive capture asks once about the repository's text for models: a yes sends it, a no
/// leaves it out and is remembered, so neither this nor later runs ask or warn again.
#[test]
fn interactive_capture_asks_once_about_the_repository_text() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !task_installed() {
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let llm = runtime.block_on(async {
        let llm = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": r#"{"items":[{"kind":"todo","description":"Buy oat milk","project":null,"due":null,"priority":null,"tags":[]}]}"#}}]
            })))
            .mount(&llm)
            .await;
        llm
    });
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let last_body = || {
        let requests = runtime.block_on(llm.received_requests()).unwrap();
        String::from_utf8_lossy(&requests.last().unwrap().body).into_owned()
    };
    let capture = |answer: Option<&[u8]>| {
        let mut term =
            Terminal::launch(
                env.cmd()
                    .args(["--plain", "--no-notify", "text", "buy oat milk"]),
            );
        if let Some(answer) = answer {
            let frame = term.wait_until("[y/N]");
            assert!(
                frame.contains("Only tasks about the paper") && frame.contains("RoPE"),
                "{frame}"
            );
            term.master().write_all(answer).unwrap();
        }
        let frame = term.wait_until("[Y/n/e]");
        term.master().write_all(b"n\n").unwrap();
        assert!(term.wait_exit().success());
        frame
    };

    write(
        env.repo.join(".taskvoice.toml"),
        "vocabulary = [\"RoPE\"]\ninstructions = \"Only tasks about the paper\"\n",
    )
    .unwrap();
    let frame = capture(Some(b"y\n"));
    assert!(frame.contains("Approved"), "{frame}");
    assert!(last_body().contains("Only tasks about the paper"));
    let frame = capture(None);
    assert!(!frame.contains("[y/N]"), "asked once: {frame}");

    write(
        env.repo.join(".taskvoice.toml"),
        "vocabulary = [\"RoPE\"]\ninstructions = \"Only tasks about the paper, urgent\"\n",
    )
    .unwrap();
    let mut term =
        Terminal::launch(
            env.cmd()
                .args(["--plain", "--no-notify", "text", "buy oat milk"]),
        );
    let frame = term.wait_until("[y/N]");
    // Where the sentence wraps depends on the length of the path in it.
    let words = frame.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains("changed since you last decided"), "{frame}");
    term.master().write_all(b"n\n").unwrap();
    let frame = term.wait_until("[Y/n/e]");
    assert!(frame.contains("Declined"), "{frame}");
    term.master().write_all(b"n\n").unwrap();
    assert!(term.wait_exit().success());
    assert!(!last_body().contains("urgent"));

    let frame = capture(None);
    assert!(
        !frame.contains("[y/N]") && !frame.contains("Not sent"),
        "declined stays quiet: {frame}"
    );
    assert!(!last_body().contains("urgent"));
}

/// A capture from an audio file starts at `File`, not at a recording that never happened, and goes
/// through Review like a spoken one.
#[test]
fn a_capture_from_an_audio_file_starts_at_file_and_goes_through_review() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !task_installed() {
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "buy oat milk"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(support::chat_reply(
                    r#"{"items":[{"kind":"todo","description":"Buy oat milk"}]}"#,
                )),
            )
            .mount(&server)
            .await;
        server
    });
    let url = format!("{}/v1", server.uri());
    let env = IsolatedEnv::new(&url, &url);
    let wav = env.repo.join("memo.wav");
    let samples: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    write(
        &wav,
        taskvoice::testing::encode_mono_wav_i16(&samples, 16_000).unwrap(),
    )
    .unwrap();

    let mut term = Terminal::launch(
        env.cmd()
            .args(["--no-notify", "record", "--file"])
            .arg(&wav),
    );
    let shown = term.wait_until_all(&["Buy oat milk", "[Enter] save"]);
    assert!(shown.contains("File ▸"), "{shown}");
    assert!(!shown.contains("Rec ▸"), "{shown}");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Buy oat milk");
}

/// How long an interactive screen may take to end after its terminal closes. Generous for a loaded
/// machine, yet below the 15 s an [`IsolatedEnv`] gives a server to answer: a progress screen that
/// waited for its slow server instead of ending still fails.
const HANG_UP_EXIT: Duration = Duration::from_secs(10);

/// Run `args`, close the terminal once `shown` is on screen, and check the process ends promptly
/// as stopped by a hang-up, with and without the PTY as its controlling terminal (only the former
/// sends SIGHUP; the latter only sees its input end), and when a shell that owns the terminal
/// exits along with it.
fn assert_ends_when_the_terminal_closes(env: &IsolatedEnv, args: &[&str], shown: &str) {
    for controlling in [true, false] {
        let mut term = Terminal::launch_with(env.cmd().args(args), controlling);
        term.wait_until(shown);
        term.hang_up();
        let status = term.exit_within(HANG_UP_EXIT).unwrap_or_else(|| {
            panic!(
                "`taskvoice {}` kept running after its terminal closed (controlling terminal: {controlling})",
                args.join(" ")
            )
        });
        assert_eq!(status.code(), Some(1), "{args:?}: {status}");
    }
    let (mut term, ended) = Terminal::launch_in_shell(env.cmd().args(args));
    term.wait_until(shown);
    term.hang_up();
    let mut fd = libc::pollfd {
        fd: ended.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll references a single live pollfd for the call.
    let ready = unsafe { libc::poll(&mut fd, 1, HANG_UP_EXIT.as_millis() as i32) };
    assert_eq!(
        ready,
        1,
        "`taskvoice {}` kept running after its terminal and shell were gone",
        args.join(" ")
    );
}

#[test]
fn closing_the_terminal_ends_the_setup_wizard() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let before = std::fs::read(&env.config_path).unwrap();
    assert_ends_when_the_terminal_closes(&env, &["init"], "Update it?");
    assert_eq!(std::fs::read(&env.config_path).unwrap(), before);
}

#[test]
fn closing_the_terminal_ends_today_and_triage() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    assert_ends_when_the_terminal_closes(&env, &["today"], "Revisit baseline");
    assert_ends_when_the_terminal_closes(
        &env,
        &["triage", "--stale-days", "0"],
        "Revisit baseline",
    );
    assert_eq!(env.export()[0]["status"], "pending");
}

#[test]
fn closing_the_terminal_in_review_keeps_the_saved_capture_for_retry() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("closed.items.json");
    write(
        &path,
        r#"{"items":[{"kind":"todo","description":"Survive the closed terminal"}]}"#,
    )
    .unwrap();
    assert_ends_when_the_terminal_closes(&env, &["retry"], "Survive the closed terminal");
    assert!(env.export().is_empty());
    assert!(path.exists(), "the capture left the retry queue");
    let retried = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(retried.status.success(), "{retried:?}");
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Survive the closed terminal");
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_terminal_in_text_review_ends_the_capture() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content":
                    r#"{"items":[{"kind":"todo","description":"Send the draft","project":null,"due":null,"priority":null,"tags":[]}]}"#
                }}]
            })),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    tokio::task::block_in_place(|| {
        assert_ends_when_the_terminal_closes(&env, &["text", "send the draft"], "Send the draft");
    });
}

#[test]
fn a_termination_signal_restores_a_live_terminal() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let mut term = Terminal::launch(env.cmd().arg("today"));
        term.wait_until("Revisit baseline");
        assert!(!term.in_line_mode(), "the view runs in raw mode");
        // SAFETY: signal only our unreaped child.
        let result = unsafe { libc::kill(term.child.id() as i32, signal) };
        support::assert_os_ok(result, "kill");
        let status = term
            .exit_within(HANG_UP_EXIT)
            .expect("the view ignored the signal");
        assert_eq!(status.code(), Some(1));
        assert!(term.in_line_mode(), "the terminal was left in raw mode");
    }
}

/// An LLM endpoint that answers `content` only after a long delay, so the command is still on
/// its progress screen when the terminal closes.
async fn slow_llm(content: &str) -> wiremock::MockServer {
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_json(serde_json::json!({"choices": [{"message": {"content": content}}]})),
        )
        .mount(&llm)
        .await;
    llm
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_terminal_on_a_progress_screen_ends_the_command() {
    if !task_installed() {
        return;
    }
    let llm = slow_llm(r#"{"items":[]}"#).await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    tokio::task::block_in_place(|| {
        assert_ends_when_the_terminal_closes(
            &env,
            &["text", "send the draft"],
            "Sorting into tasks",
        );
        assert_ends_when_the_terminal_closes(&env, &["ask", "what is due"], "Answering");
    });
}

/// A usage error on a terminal breaks between words, in color, and is still exit code 2.
#[test]
fn a_usage_error_breaks_between_words_on_a_terminal() {
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = Terminal::launch(
        env.cmd()
            .args(["add", "Book the room", "--due", "nextweek"]),
    );
    let shown = term.wait_until("For more information");
    assert!(
        shown.contains("invalid value 'nextweek' for '--due <DATE>'"),
        "{shown}"
    );
    for word in [
        "`tomorrow`,",
        "weekday such as `fri`,",
        "`2027-01-15T14:30`",
    ] {
        assert!(shown.contains(word), "{word}: {shown}");
    }
    assert_eq!(term.wait_exit().code(), Some(2));
}

/// Review of several items offers to skip one, also beside the longer key of a similar task.
#[tokio::test(flavor = "multi_thread")]
async fn review_offers_to_skip_beside_the_key_for_a_similar_task() {
    if !task_installed() {
        return;
    }
    let content = r#"{"items":[{"kind":"todo","description":"Send draft"},{"kind":"todo","description":"Book the train"}]}"#;
    let (env, _llm) = env_with_model_reply(content).await;
    env.task(&["add", "project:paper.ablation", "Send draft to the editor"]);
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["text", "Send the draft, book the train"]));
        let frame = term.wait_until("[?] more");
        assert!(frame.contains("[Space] skip"), "{frame}");
        assert!(frame.contains("[a] "), "{frame}");
        term.master().write_all(b"\x03").unwrap();
        term.wait_exit();
    });
}

/// While a meeting is summarized the screen says how to stop and what is kept then; `q` stops
/// like Esc, and the meeting can be picked up again.
#[tokio::test(flavor = "multi_thread")]
async fn a_meeting_summary_can_be_stopped_and_says_that_the_transcript_is_kept() {
    if !task_installed() {
        return;
    }
    let llm = slow_llm("{}").await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    write(env.repo.join("notes.txt"), "Ana sends the draft on Friday.").unwrap();
    tokio::task::block_in_place(|| {
        for key in [&b"\x1b"[..], b"q"] {
            let args = ["meeting", "--transcript", "notes.txt"];
            let mut term = Terminal::launch(env.cmd().args(args));
            term.wait_until("[Esc] stop, the transcript is kept");
            term.master().write_all(key).unwrap();
            term.wait_until("Stopped before the summary. The transcript is saved:");
            assert!(term.wait_exit().success());
        }
        let kept = env.cmd().args(["meeting", "list", "--json"]).output();
        let kept: Vec<serde_json::Value> = serde_json::from_slice(&kept.unwrap().stdout).unwrap();
        assert_eq!(kept.len(), 2, "{kept:?}");
    });
}

/// Typed words are on disk before the language model gets them, like a recording: closing the
/// window while it is still thinking loses nothing, and discarding them leaves no copy behind.
#[tokio::test(flavor = "multi_thread")]
async fn typed_words_survive_a_closed_terminal_and_leave_nothing_when_discarded() {
    if !task_installed() {
        return;
    }
    let llm = slow_llm(r#"{"items":[]}"#).await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let in_flight = || {
        std::fs::read_dir(env.state_dir.join("processing"))
            .map(|dir| dir.count())
            .unwrap_or_default()
    };
    tokio::task::block_in_place(|| {
        // `q` leaves this screen as it leaves every other one.
        for key in [&b"\x1b"[..], b"q"] {
            let mut term = Terminal::launch(env.cmd().args(["text", "Book the room"]));
            term.wait_until("[Esc] discard");
            assert_eq!(in_flight(), 1, "the words are not on disk yet");
            term.master().write_all(key).unwrap();
            assert!(term.wait_exit().success());
            assert_eq!((in_flight(), env.failed_captures().len()), (0, 0));
        }
        let args = ["text", "Email reviewers by Friday"];
        assert_ends_when_the_terminal_closes(&env, &args, "Sorting into tasks");
    });
    // Each of the helper's three runs kept the words.
    let saved = env.failed_captures();
    assert_eq!((in_flight(), saved.len()), (0, 3), "{saved:?}");
    for capture in saved {
        assert_eq!(
            std::fs::read_to_string(&capture).unwrap(),
            "Email reviewers by Friday"
        );
    }
    assert!(env.export().is_empty());
}

/// `r` sends the same words to the language model again, so a server that was only starting costs
/// one key instead of saying it all again.
#[tokio::test(flavor = "multi_thread")]
async fn r_sorts_the_same_words_again_once_the_model_answers() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let rejects = wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .mount_as_scoped(&llm)
        .await;
    let mut term = tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["text", "Email reviewers by Friday"]));
        let asked = words_on(&term.wait_until("[s] keep in the inbox"));
        assert!(asked.contains("rejected the API key"), "{asked}");
        term
    });
    drop(rejects);
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(support::chat_reply(
                r#"{"items":[{"kind":"todo","description":"Email the reviewers"}]}"#,
            )),
        )
        .mount(&llm)
        .await;
    tokio::task::block_in_place(|| {
        term.master().write_all(b"r").unwrap();
        term.wait_until_all(&["Email the reviewers", "[Enter] save"]);
        term.master().write_all(b"\r").unwrap();
        let (status, output) = term.output_until_exit();
        assert!(status.success(), "{output:?}");
        assert!(!output.contains("word for word"), "{output:?}");
    });
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["description"], "Email the reviewers");
    assert!(env.failed_captures().is_empty());
}

/// Whether every line feed in `output` returns to the first column (`\r\n`), as on a terminal in
/// its normal line mode. In raw mode a bare `\n` moves down without returning, so each line of a
/// permanent print starts where the previous one ended.
fn lines_start_at_column_zero(output: &str) -> bool {
    output
        .match_indices('\n')
        .all(|(at, _)| output[..at].ends_with('\r'))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_meeting_summary_card_is_printed_in_line_mode() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": serde_json::json!({
                    "title": "Design discussion",
                    "summary": "We will meet next week.",
                    "key_decisions": ["Ship the parser first"],
                    "items": [{"kind": "todo", "description": "Schedule the next meeting"}]
                }).to_string()}}]
            })),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    write(env.repo.join("notes.txt"), "Schedule the next meeting.").unwrap();
    tokio::task::block_in_place(|| {
        // The card, then Review of the proposed task.
        let mut term = Terminal::launch(env.cmd().args(["meeting", "--transcript", "notes.txt"]));
        let shown = term.wait_until("Schedule the next meeting");
        // Review keeps the meeting's stepper instead of switching to the capture one.
        let review = &shown[shown.rfind("Ship the parser first").expect("card printed")..];
        assert!(review.contains("● Review"), "{review:?}");
        assert!(review.contains("Summarize"), "{review:?}");
        assert!(!review.contains("Sort"), "{review:?}");
        // A transcript was neither recorded nor transcribed here.
        for step in ["Record", "Transcribe"] {
            assert!(!shown.contains(step), "{shown:?}");
        }
        let card = &shown[shown.find("Design discussion").expect("card printed")..];
        let card = &card[..card.find("Ship the parser first").expect("card complete")];
        assert!(
            card.contains('\n') && lines_start_at_column_zero(card),
            "{card:?}"
        );
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
        assert_eq!(env.export().len(), 1);

        // Reprocessing a committed meeting prints the card and a note that the commit is
        // skipped, both before any Review.
        let mut term = Terminal::launch(env.cmd().args(["meeting", "reprocess", "latest"]));
        let (status, output) = term.output_until_exit();
        assert!(status.success(), "{output:?}");
        let printed = &output[output.find("Design discussion").expect("card printed")..];
        assert!(
            printed.contains("1 item was already saved from this meeting"),
            "{printed:?}"
        );
        assert!(printed.contains("`--recommit`"), "{printed:?}");
        assert!(lines_start_at_column_zero(printed), "{printed:?}");
    });
}

/// A meeting's note is saved before its tasks are reviewed: leaving Review says that it stays
/// and does not talk of discarding.
#[tokio::test(flavor = "multi_thread")]
async fn leaving_a_meetings_review_saves_no_tasks_and_keeps_the_note() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(support::chat_reply(
                r#"{"title":"Design discussion","summary":"We will meet next week.","items":[{"kind":"todo","description":"Schedule the next meeting"}]}"#,
            )),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    write(env.repo.join("notes.txt"), "Schedule the next meeting.").unwrap();
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["meeting", "--transcript", "notes.txt"]));
        let review = term.wait_until("[Esc] leave");
        assert!(review.contains("Schedule the next meeting"), "{review}");
        term.master().write_all(b"\x1b").unwrap();
        let asked = term.wait_until("Save no tasks? The meeting note stays. [y] yes");
        assert!(!asked.contains("Discard"), "{asked}");
        term.master().write_all(b"y").unwrap();
        let (status, output) = term.output_until_exit();
        assert!(status.success(), "{output:?}");
        let said = words_on(&output);
        assert!(
            said.contains("No tasks saved. The meeting note stays. `taskvoice meeting reprocess ")
                && said.contains("proposes its tasks again."),
            "{output:?}"
        );
    });
    assert!(env.export().is_empty());
    let notes = env.cmd().args(["meeting", "show", "latest"]).output();
    let shown = String::from_utf8_lossy(&notes.unwrap().stdout).into_owned();
    assert!(shown.contains("We will meet next week."), "{shown}");
}

#[test]
fn a_quick_double_esc_in_review_asks_and_only_y_discards() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("discard.items.json");
    write(
        &path,
        r#"{"items":[{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"}]}"#,
    )
    .unwrap();
    write(env.repo.join("editor.sh"), "touch editor-opened\n").unwrap();
    let mut term = Terminal::launch(env.cmd().arg("retry").env("VISUAL", "sh ./editor.sh"));
    term.wait_until("Draft two");
    // Esc, a quick second Esc (taken for the same key held down), then keys that would edit,
    // skip and commit: while the question is open none of them acts on Review.
    for keys in [&b"\x1b"[..], b"\x1b", b"E", b" ", b"\r", b"q"] {
        term.master().write_all(keys).unwrap();
        std::thread::sleep(Duration::from_millis(60));
    }
    // Leaving deletes nothing here, so the question does not say "discard".
    let frame = term.wait_until("Leave Review? It stays in the inbox. [y] yes");
    assert!(!frame.contains("Discard"), "{frame}");
    assert!(
        term.child.try_wait().unwrap().is_none(),
        "Review ended early"
    );
    // Keys are handled in order: once `y` has left Review, every key before it has been handled
    // too.
    term.master().write_all(b"y").unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success());
    assert!(output.contains(STAYS_IN_THE_INBOX), "{output:?}");
    assert!(
        !env.repo.join("editor-opened").exists(),
        "a key reached Review"
    );
    assert!(env.export().is_empty());
    assert!(path.exists(), "a discarded retry keeps its saved capture");
}

/// The words on a screen without cursor movement and line breaks, so that a sentence can be
/// looked for wherever it wrapped.
fn words_on(screen: &str) -> String {
    let mut text = String::new();
    let mut chars = screen.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // A control sequence ends at its first letter.
            chars.by_ref().find(char::is_ascii_alphabetic);
            text.push(' ');
        } else {
            text.push(c);
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A chat server that streams `first` at once and the rest of the answer only when `release`
/// gets a message (or never, when it is dropped). It serves one request.
fn streaming_llm(
    first: &str,
) -> (
    String,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let first = first.to_string();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        // Read the whole request before answering.
        let mut request = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = socket.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length: usize = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
            if n == 0 {
                return;
            }
        }
        let event = |content: &str, finish: Option<&str>| {
            let data = serde_json::json!({"choices": [{"delta": {"content": content}, "finish_reason": finish}]});
            let text = format!("data: {data}\n\n");
            format!("{:x}\r\n{text}\r\n", text.len())
        };
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(event(&first, None).as_bytes());
        let _ = socket.flush();
        if released.recv().is_ok() {
            let done = "data: [DONE]\n\n";
            let _ = socket.write_all(event("- Second line\n", Some("stop")).as_bytes());
            let _ = socket.write_all(format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len()).as_bytes());
            let _ = socket.flush();
        }
    });
    (url, release, server)
}

/// On a terminal the first line of the answer is shown while the server is still
/// sending the rest, and the lines start at the first column although the terminal is raw.
#[test]
fn an_answer_is_shown_while_it_arrives() {
    if !task_installed() {
        return;
    }
    let (url, release, server) = streaming_llm("<think>plan</think>- First line\n");
    let env = IsolatedEnv::new(&support::net::unreachable_url(), &url);
    let mut term = Terminal::launch(env.cmd().args(["ask", "what is due"]));
    let shown = term.wait_until("First line");
    assert!(
        !shown.contains("Second line") && !shown.contains("plan"),
        "{shown:?}"
    );
    release.send(()).unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output:?}");
    assert!(output.contains("Second line"), "{output:?}");
    // A terminal gets the scope searched after the answer.
    assert!(output.contains("Searched 0 of 0 open tasks"), "{output:?}");
    let answer = &shown[shown.find("First line").unwrap()..];
    assert!(
        lines_start_at_column_zero(&format!("{answer}{output}")),
        "{output:?}"
    );
    assert!(term.in_line_mode());
    server.join().unwrap();
}

/// A spoken question stays on the screen above its answer, so that a misheard word shows, and its
/// steps are those of a question: nothing is structured or committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_question_stays_above_its_answer() {
    if !task_installed() {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"text": "What did the auditor ask for?"})),
        )
        .mount(&asr)
        .await;
    let (llm, release, server) = streaming_llm("- First line\n");
    release.send(()).unwrap();
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &llm);
    let wav = env.repo.join("question.wav");
    write(&wav, b"RIFFmock").unwrap();
    tokio::task::block_in_place(|| {
        let mut command = env.cmd();
        command
            .env("NO_COLOR", "1")
            .args(["ask", "--file"])
            .arg(&wav);
        let (status, plain) = Terminal::launch(&mut command).output_until_exit();
        assert!(status.success(), "{plain:?}");
        assert!(plain.contains("● Transcribe ▸ Answer"), "{plain:?}");
        assert!(!plain.contains("Sort"), "{plain:?}");
        // Written once, for good: no later frame repeats it, and the answer follows below.
        assert_eq!(plain.matches("auditor").count(), 1, "{plain:?}");
        assert!(
            plain.contains("  ? What did the auditor ask for?\r\n"),
            "{plain:?}"
        );
        let asked = plain.find("auditor").unwrap();
        assert!(asked < plain.find("Second line").unwrap(), "{plain:?}");
    });
    server.join().unwrap();
}

/// Esc while the answer arrives stops it cleanly: the terminal is restored and nothing else is
/// printed after "Stopped.".
#[test]
fn esc_stops_a_streamed_answer() {
    if !task_installed() {
        return;
    }
    let (url, release, server) = streaming_llm("- First line\n");
    let env = IsolatedEnv::new(&support::net::unreachable_url(), &url);
    let mut term = Terminal::launch(env.cmd().args(["ask", "what is due"]));
    term.wait_until("First line");
    term.master().write_all(b"\x1b").unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output:?}");
    assert!(output.contains("Stopped."), "{output:?}");
    assert!(term.in_line_mode());
    drop(release);
    server.join().unwrap();
}

/// The question before a saved capture is dropped for good shows the words that would be lost.
#[test]
fn the_drop_question_shows_the_words_it_would_drop() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join("draft.txt");
    write(&path, "Send the draft to the editor").unwrap();
    let mut term = Terminal::launch(env.cmd().args(["retry", "--drop"]));
    let asked = term.wait_until("? [y/N]: ");
    assert!(
        asked.contains("“Send the draft to the editor”"),
        "{asked:?}"
    );
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    assert!(path.exists());
}

/// Correcting a misheard term in the editor offers to remember its spelling with `m`;
/// nothing is remembered without that key.
#[test]
fn correcting_a_misheard_term_in_the_editor_offers_to_remember_it() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    write(
        queue.join("review.items.json"),
        r#"{"items":[{"kind":"todo","description":"Fine-tune Laura on the benchmark"}]}"#,
    )
    .unwrap();
    write(
        env.repo.join("editor.sh"),
        "sed 's/Laura/LoRA/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().arg("retry").env("VISUAL", "sh ./editor.sh"));
    term.wait_until("Fine-tune Laura");
    term.master().write_all(b"E").unwrap();
    term.wait_until("Corrected “Laura” to “LoRA”: press m to remember the spelling.");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(
        env.export()[0]["description"],
        "Fine-tune LoRA on the benchmark"
    );
    assert!(!env.state_dir.join("spellings.json").exists());
}

/// What `taskvoice harvest` proposed from an agent session opens in Review like any
/// inbox capture, and only confirming it writes the tasks, which name the session they came from.
#[tokio::test(flavor = "multi_thread")]
async fn a_harvested_session_waits_in_the_inbox_until_review_confirms_it() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            support::chat_reply(
                r#"{"items":[{"kind":"finding","description":"Pinning tokenizer v1 fixed the BPE test","project":null,"due":null,"priority":null,"tags":[]},{"kind":"todo","description":"Report the BPE change upstream","project":null,"due":null,"priority":null,"tags":[]}]}"#,
            ),
        ))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(&env.config_path)
        .unwrap();
    writeln!(config, "\n[agents]\nharvest_sessions = true").unwrap();
    let transcript = env._tmp.path().join("rollout.jsonl");
    write(
        &transcript,
        serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": "Pinning tokenizer v1 fixed it."}
        ]}})
        .to_string(),
    )
    .unwrap();
    // The worker `harvest` starts, run in the foreground here.
    let worker = env
        .cmd()
        .args(["_harvest", "--agent", "codex", "--transcript"])
        .arg(&transcript)
        .output()
        .unwrap();
    assert!(worker.status.success(), "{worker:?}");
    assert!(env.export().is_empty());

    let listed = env.cmd().args(["inbox", "--list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains("agent · 2 proposals") && listed.contains("Codex session"),
        "{listed}"
    );
    let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox"]));
    let frame = term.wait_until("[Enter] save");
    assert!(
        frame.contains("Proposed from: Codex session, 20"),
        "{frame}"
    );
    assert!(!frame.contains("ranscript"), "{frame}");
    term.master().write_all(b"\x03").unwrap();
    term.wait_until(STAYS_IN_THE_INBOX);
    term.wait_exit();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "--no-notify", "inbox"]));
    let frame = term.wait_until("[Y/n/e]");
    assert!(frame.contains("Report the BPE change upstream"), "{frame}");
    assert!(
        frame.contains("Proposed from: Codex session, 20"),
        "{frame}"
    );
    // The session's words are not kept, so there is no transcript to quote or attach.
    assert!(!frame.contains("ranscript"), "{frame}");
    term.master().write_all(b"y\n").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    let todo = tasks
        .iter()
        .find(|task| task["status"] == "pending")
        .unwrap();
    assert_eq!(todo["description"], "Report the BPE change upstream");
    assert_eq!(todo["project"], "paper.ablation");
    let notes = todo["annotations"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{todo}");
    let note = notes[0]["description"].as_str().unwrap();
    assert!(note.starts_with("source: Codex session, 20"), "{todo}");
}

/// Today says as it opens that captures wait in the inbox, and makes room for the next message.
#[test]
fn today_mentions_waiting_captures_as_it_opens() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Prepare figures"]);
    queue_in_inbox(
        &env,
        "20261222-091500-000-aaaaaa",
        r#""transcript": "Book the room""#,
    );
    let mut term = Terminal::launch(env.cmd().arg("today"));
    let shown = term.wait_until("[q] quit");
    assert!(
        shown.contains("1 capture waits in the inbox: run `taskvoice inbox`"),
        "{shown}"
    );
    term.master().write_all(b"p").unwrap();
    let changed = term.wait_until("Priority H: Prepare figures");
    let after = changed.rsplit("Priority H").next().unwrap();
    assert!(!after.contains("waits in the inbox"), "{after}");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
}

/// Put an entry in the inbox as the hotkey would: `body` is the payload after `"v": 1`.
fn queue_in_inbox(env: &IsolatedEnv, name: &str, body: &str) -> std::path::PathBuf {
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join(format!("{name}.inbox.json"));
    write(&path, format!(r#"{{"v": 1, {body}}}"#)).unwrap();
    write(
        queue.join(format!("{name}.inbox.json.meta.json")),
        serde_json::to_string(&serde_json::json!({
            "v": 1,
            "project": "paper.ablation",
            "cwd": env.repo,
            "stage": "inbox",
            "created_at": "2026-12-22T09:15:00Z",
            "captured_at": "2026-12-22T10:15:00+01:00",
        }))
        .unwrap(),
    )
    .unwrap();
    path
}

/// `taskvoice inbox` opens the oldest capture in Review, commits it once and leaves the
/// rest waiting; the list shows when, where from and the words; a target changed since the
/// capture is flagged, and cancelling keeps the capture.
#[test]
fn the_inbox_reviews_the_oldest_capture_and_lets_the_rest_wait() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Run the ablation"]);
    let task = env.export()[0].clone();
    let uuid = task["uuid"].as_str().unwrap();
    let modified = task["modified"].as_str().unwrap();
    let done = queue_in_inbox(
        &env,
        "20261222-091500-000-aaaaaa",
        &format!(
            r#""source": "hotkey", "transcript": "the ablation run is done",
            "items": [{{"kind": "complete", "target": "{uuid}"}}],
            "targets": [{{"uuid": "{uuid}", "id": 1, "modified": "{modified}"}}]"#
        ),
    );
    let email = queue_in_inbox(
        &env,
        "20261222-093000-000-bbbbbb",
        r#""source": "hotkey", "transcript": "email the reviewers",
        "items": [{"kind": "todo", "description": "Email the reviewers"}]"#,
    );

    let listed = env.cmd().args(["inbox", "--list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.contains("◆ Inbox: 2 captures wait\n"), "{listed}");
    assert!(
        listed.contains("\n  1  ")
            && listed.contains("proj:paper.ablation · hotkey · 1 proposal")
            && listed.contains("\n     the ablation run is done\n  2  "),
        "{listed}"
    );
    let status = env.cmd().args(["status", "--json"]).output().unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["inbox"], 2);

    let mut term = Terminal::launch(env.cmd().args(["--plain", "--no-notify", "inbox"]));
    let frame = term.wait_until("[Y/n/e]");
    assert!(
        frame.contains("↻ Opening “the ablation run is done”"),
        "{frame}"
    );
    assert!(!frame.contains("changed since"), "{frame}");
    term.master().write_all(b"y\n").unwrap();
    let frame = term.wait_until("more capture waits in the inbox");
    assert!(term.wait_exit().success(), "{frame}");
    assert_eq!(env.export()[0]["status"], "completed");
    assert!(
        !done.exists()
            && !env
                .state_dir
                .join("failed/20261222-091500-000-aaaaaa.inbox.json.meta.json")
                .exists()
    );
    assert!(email.exists());

    // Someone edits the target of a waiting capture: opening it says so.
    env.task(&["add", "project:paper.ablation", "Book the room"]);
    let room = env
        .export()
        .into_iter()
        .find(|t| t["description"] == "Book the room")
        .unwrap();
    let room_uuid = room["uuid"].as_str().unwrap().to_string();
    let changed = queue_in_inbox(
        &env,
        "20261222-080000-000-cccccc",
        &format!(
            r#""source": "hotkey", "transcript": "the room is booked",
            "items": [{{"kind": "complete", "target": "{room_uuid}"}}],
            "targets": [{{"uuid": "{room_uuid}", "id": 1, "modified": "20200101T000000Z"}}]"#
        ),
    );
    let mut term = Terminal::launch(env.cmd().args(["--plain", "--no-notify", "inbox"]));
    let frame = term.wait_until("[Y/n/e]");
    assert!(
        frame.contains("changed since this was captured: #1 was edited"),
        "{frame}"
    );
    term.master().write_all(b"n\n").unwrap();
    term.wait_until(STAYS_IN_THE_INBOX);
    assert!(term.wait_exit().success());
    assert!(changed.exists());
    assert_eq!(
        env.export()
            .into_iter()
            .filter(|t| t["status"] == "pending")
            .count(),
        1
    );
}

/// An inbox capture a newer taskvoice wrote is listed with a warning and never opened, a
/// claim left by a crash is a pending check rather than a capture to open again, and closing
/// the terminal in the inbox's Review keeps the capture.
#[test]
fn the_inbox_refuses_newer_entries_reports_claims_and_survives_a_closed_terminal() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let newer = env
        .state_dir
        .join("failed/20261222-070000-000-dddddd.inbox.json");
    create_dir_all(newer.parent().unwrap()).unwrap();
    write(
        &newer,
        r#"{"v": 2, "source": "watch", "transcript": "x", "plan": {}}"#,
    )
    .unwrap();
    let listed = env.cmd().args(["inbox", "--json"]).output().unwrap();
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(
        listed[0]["error"]
            .as_str()
            .is_some_and(|e| e.contains("newer taskvoice")),
        "{listed}"
    );
    let mut term = Terminal::launch(env.cmd().args(["--plain", "inbox"]));
    let frame = term.wait_until("newer taskvoice");
    assert_eq!(term.wait_exit().code(), Some(1), "{frame}");
    assert!(newer.exists());
    std::fs::remove_file(&newer).unwrap();

    let claimed = env
        .state_dir
        .join("failed/20261222-071500-000-eeeeee.inbox.json.committing");
    write(
        &claimed,
        r#"{"v": 1, "source": "hotkey", "transcript": "x"}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "inbox"]));
    let frame = term.wait_until("The inbox is empty.");
    assert!(
        frame.contains("A save was interrupted: check in Taskwarrior what of it is there."),
        "{frame}"
    );
    assert!(term.wait_exit().success());
    assert!(claimed.exists());

    let waiting = queue_in_inbox(
        &env,
        "20261222-093000-000-ffffff",
        r#""source": "hotkey", "transcript": "email the reviewers",
        "items": [{"kind": "todo", "description": "Email the reviewers"}]"#,
    );
    assert_ends_when_the_terminal_closes(&env, &["inbox"], "Email the reviewers");
    assert!(waiting.exists());
    assert!(env.export().is_empty());
}

/// Words queued without proposals are structured when opened; when the model is still
/// unavailable, leaving keeps them in the inbox without duplicating them into the retry queue.
#[test]
fn unstructured_words_in_the_inbox_stay_there_while_the_model_is_down() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let entry = queue_in_inbox(
        &env,
        "20261222-093000-000-gggggg",
        r#""source": "import", "transcript": "email the reviewers", "source_file": "memo.m4a""#,
    );
    let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox"]));
    let screen = term.wait_until("[Esc] leave");
    assert!(!screen.contains("[s] keep in the inbox"), "{screen}");
    assert!(!screen.contains("[Esc] discard"), "{screen}");
    term.master().write_all(b"\x1b").unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output:?}");
    assert!(output.contains(STAYS_IN_THE_INBOX), "{output:?}");
    assert!(entry.exists());
    assert!(env.failed_captures().is_empty());

    // Closing the terminal on the same screen also keeps the entry in the inbox without
    // writing a duplicate failed capture.
    assert_ends_when_the_terminal_closes(&env, &["--no-notify", "inbox"], "[Esc] leave");
    assert!(entry.exists());
    assert!(env.failed_captures().is_empty());
}

/// Leaving Review keeps an inbox entry, so the question and the last line say where it stays.
#[test]
fn leaving_an_inbox_review_says_the_capture_stays() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let id = "20261222-093000-000-gggggg";
    let name = format!("{id}.inbox.json");
    let entry = queue_in_inbox(
        &env,
        id,
        r#""source": "import", "transcript": "email the reviewers", "source_file": "memo.m4a",
           "items": [{"kind": "todo", "description": "Email the reviewers"}]"#,
    );
    let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox"]));
    term.wait_until("Email the reviewers");
    term.master().write_all(b"\x1b").unwrap();
    let frame = term.wait_until("Leave Review? It stays in the inbox. [y] yes");
    assert!(!frame.contains("Discard"), "{frame}");
    term.master().write_all(b"y").unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output:?}");
    assert!(output.contains(STAYS_IN_THE_INBOX), "{output:?}");
    assert!(entry.exists());

    let dropped = env.cmd().args(["inbox", &name, "--drop"]).output();
    let dropped = dropped.unwrap();
    assert!(dropped.status.success());
    assert!(!entry.exists());
}

/// Save words in `failed/` as a capture whose model call failed does.
fn save_failed_words(env: &IsolatedEnv, name: &str, words: &str) -> std::path::PathBuf {
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    let path = queue.join(format!("{name}.items.json"));
    write(
        &path,
        serde_json::json!({
            "items": [{"kind": "todo", "description": words}],
            "transcript": words,
        })
        .to_string(),
    )
    .unwrap();
    write(
        queue.join(format!("{name}.items.json.meta.json")),
        serde_json::json!({
            "v": 1,
            "project": "paper.ablation",
            "cwd": env.repo,
            "stage": "commit",
            "created_at": "2026-12-22T09:15:00Z",
        })
        .to_string(),
    )
    .unwrap();
    path
}

/// Queue one proposed task in the inbox as the hotkey would.
fn queue_task(env: &IsolatedEnv, name: &str, words: &str) -> std::path::PathBuf {
    queue_in_inbox(
        env,
        name,
        &format!(
            r#""source": "hotkey", "transcript": "{words}",
            "items": [{{"kind": "todo", "description": "{words}"}}]"#
        ),
    )
}

/// The descriptions of every task, sorted.
fn saved_tasks(env: &IsolatedEnv) -> Vec<String> {
    let mut tasks: Vec<String> = env
        .export()
        .iter()
        .map(|task| task["description"].as_str().unwrap().to_owned())
        .collect();
    tasks.sort();
    tasks
}

/// `inbox N` opens a queued and a failed capture alike: it says which one by its words, saves it
/// once, and leaves the others; `undo` names where the change came from.
#[test]
fn a_number_opens_the_capture_the_list_showed_whichever_kind_it_is() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let first = queue_task(&env, "20261222-091500-000-aaaaaa", "Email the reviewers");
    let second = save_failed_words(&env, "20261222-093000-000-bbbbbb", "Book the train");
    let third = queue_task(&env, "20261222-101500-000-cccccc", "Call the printer");

    let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox", "2"]));
    let frame = term.wait_until("[Enter] save");
    assert!(frame.contains("Opening"), "{frame}");
    assert!(frame.contains("“Book the train”"), "{frame}");
    assert!(frame.contains("Taskwarrior refused it"), "{frame}");
    assert!(!frame.contains("Email the reviewers"), "{frame}");
    term.master().write_all(b"\r").unwrap();
    let (status, output) = term.output_until_exit();
    assert!(status.success(), "{output}");
    assert!(
        output.contains("2 more captures wait in the inbox"),
        "{output}"
    );
    assert_eq!(saved_tasks(&env), ["Book the train"]);
    assert!(!second.exists() && first.exists() && third.exists());

    // The list moved up: number 2 is now the third capture, and it opens as shown.
    let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox", "2"]));
    let frame = term.wait_until("[Enter] save");
    assert!(frame.contains("“Call the printer”"), "{frame}");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(saved_tasks(&env), ["Book the train", "Call the printer"]);
    assert!(first.exists() && !third.exists());

    let undo = env.cmd().args(["undo", "--dry-run"]).output().unwrap();
    let undo = [&undo.stdout[..], &undo.stderr[..]].concat();
    let undo = String::from_utf8_lossy(&undo);
    assert!(undo.contains("from an inbox capture"), "{undo}");
}

/// Discarding by number shows the words and asks: only `y` deletes, and only that capture.
#[test]
fn discarding_by_number_shows_the_words_and_asks() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queued = queue_task(&env, "20261222-091500-000-aaaaaa", "Email the reviewers");
    let failed = save_failed_words(&env, "20261222-093000-000-bbbbbb", "Book the train");
    for (number, words) in [("1", "Email the reviewers"), ("2", "Book the train")] {
        for answer in [&b"\r"[..], b"n\r"] {
            let mut term = Terminal::launch(env.cmd().args(["inbox", number, "--drop"]));
            let asked = term.wait_until("Discard it for good? [y/N]: ");
            assert!(asked.contains(&format!("“{words}”")), "{asked}");
            term.master().write_all(answer).unwrap();
            term.wait_until("Kept. It still waits in the inbox.");
            assert!(term.wait_exit().success());
            assert!(queued.exists() && failed.exists());
        }
    }
    let mut term = Terminal::launch(env.cmd().args(["inbox", "2", "--drop"]));
    term.wait_until("[y/N]: ");
    term.master().write_all(b"y\r").unwrap();
    let said = term.wait_until("“Book the train”");
    assert!(said.contains("✓ Discarded"), "{said}");
    assert!(term.wait_exit().success());
    assert!(queued.exists() && !failed.exists());
    assert!(
        !env.state_dir
            .join("failed/20261222-093000-000-bbbbbb.items.json.meta.json")
            .exists()
    );
    assert!(env.export().is_empty());
}

/// While one taskvoice has a capture open, another one waits for it and says so. Its number keeps
/// meaning the capture it pointed to when the command started, although the list moved up
/// meanwhile; a capture saved by the first is not opened, saved or discarded again.
#[test]
fn a_number_never_moves_to_another_capture_while_the_list_changes() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let first = save_failed_words(&env, "20261222-091500-000-aaaaaa", "Email the reviewers");
    let second = queue_task(&env, "20261222-093000-000-bbbbbb", "Book the train");
    let third = queue_task(&env, "20261222-101500-000-cccccc", "Call the printer");

    let mut reviewing = Terminal::launch(env.cmd().args(["--no-notify", "inbox", "1"]));
    reviewing.wait_until("[Enter] save");
    let waits = "Another taskvoice has a waiting capture open.";
    let mut dropping = Terminal::launch(env.cmd().args(["inbox", "2", "--drop"]));
    dropping.wait_until(waits);
    let mut opening = Terminal::launch(env.cmd().args(["--no-notify", "inbox", "1"]));
    opening.wait_until(waits);
    // The list can be read meanwhile.
    let listed = env.cmd().args(["inbox", "--json"]).output().unwrap();
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 3, "{listed}");

    reviewing.master().write_all(b"\r").unwrap();
    assert!(reviewing.wait_exit().success());
    assert_eq!(saved_tasks(&env), ["Email the reviewers"]);
    assert!(!first.exists());

    // Number 1 is gone: neither opened again nor replaced by the capture that moved up. The two
    // waiting commands get the lock in any order.
    let asked = dropping.wait_until("[y/N]: ");
    assert!(asked.contains("“Book the train”"), "{asked}");
    assert!(!asked.contains("Call the printer"), "{asked}");
    dropping.master().write_all(b"y\r").unwrap();
    assert!(dropping.wait_exit().success());
    let (status, output) = opening.output_until_exit();
    assert_eq!(status.code(), Some(1), "{output}");
    assert!(
        words_on(&output).contains("capture 1 does not wait any more"),
        "{output}"
    );
    assert!(!second.exists() && third.exists());
    assert_eq!(saved_tasks(&env), ["Email the reviewers"]);
}

/// Closing the terminal in Review started from `inbox N`, or at the question of `inbox N --drop`,
/// loses nothing and saves nothing, for either kind; afterwards the capture is saved once.
#[test]
fn closing_the_terminal_in_a_numbered_review_keeps_the_capture() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queued = queue_task(&env, "20261222-091500-000-aaaaaa", "Email the reviewers");
    let failed = save_failed_words(&env, "20261222-093000-000-bbbbbb", "Book the train");
    let before = [&queued, &failed].map(|path| std::fs::read(path).unwrap());
    assert_ends_when_the_terminal_closes(&env, &["inbox", "1"], "[Enter] save");
    assert_ends_when_the_terminal_closes(&env, &["inbox", "2"], "[Enter] save");
    assert_ends_when_the_terminal_closes(&env, &["inbox", "1", "--drop"], "[y/N]: ");
    assert_ends_when_the_terminal_closes(&env, &["inbox", "2", "--drop"], "[y/N]: ");
    assert!(env.export().is_empty());
    let after = [&queued, &failed].map(|path| std::fs::read(path).unwrap());
    assert_eq!(before, after);

    for _ in 0..2 {
        let mut term = Terminal::launch(env.cmd().args(["--no-notify", "inbox", "1"]));
        term.wait_until("[Enter] save");
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    }
    assert_eq!(saved_tasks(&env), ["Book the train", "Email the reviewers"]);
    assert_eq!(
        std::fs::read_dir(env.state_dir.join("failed"))
            .unwrap()
            .count(),
        0
    );
}

/// Open Review on a saved batch of `items` (JSON array entries) through `retry`, which needs no
/// servers, with `VISUAL` running `editor.sh` in the repository when a test writes one.
fn review_saved_items(env: &IsolatedEnv, items: &str, shown: &str) -> Terminal {
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    write(
        queue.join("review.items.json"),
        format!(r#"{{"items":[{items}]}}"#),
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().arg("retry").env("VISUAL", "sh ./editor.sh"));
    term.wait_until(shown);
    term
}

/// `?` shows every Review key in an overlay; the next key only closes it.
#[test]
fn question_mark_shows_the_review_keys_and_the_next_key_only_closes_them() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"}"#,
        "Draft two",
    );
    term.master().write_all(b"?").unwrap();
    let help = term.wait_until("any key to close");
    assert!(help.contains("Review · keys"), "{help}");
    assert!(help.contains("Skip, or bring back"), "{help}");
    // Space closes the overlay without skipping anything.
    term.master().write_all(b" ").unwrap();
    term.wait_until("Draft two");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export().len(), 2);
}

/// Keys mean in Review what they mean in the lists: `g` and `G` jump, Space skips, `e` edits in
/// place, and `x`, which deletes there, does nothing here. `p` and `t` say what they changed.
#[test]
fn review_keys_mean_the_same_as_in_the_lists() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Draft one"},{"kind":"todo","description":"Draft two"},{"kind":"todo","description":"Draft three"}"#,
        "Draft three",
    );
    term.master().write_all(b"xGp").unwrap();
    term.wait_until("Priority: high.");
    term.master().write_all(b"gt").unwrap();
    term.wait_until("Now a finding, not a task.");
    term.master().write_all(b"G ").unwrap();
    term.wait_until("save 2 of 3");
    term.master().write_all(b" ge").unwrap();
    // The project changes with the other fields.
    term.wait_until("project");
    term.master().write_all(b"\x15Finding one\r").unwrap();
    term.wait_until("FINDING  Finding one");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    let of = |title: &str| {
        tasks
            .iter()
            .find(|task| task["description"] == title)
            .unwrap_or_else(|| panic!("no {title}: {tasks:?}"))
    };
    assert_eq!(tasks.len(), 3, "{tasks:?}");
    assert_eq!(of("Draft three")["priority"], "H");
    assert_ne!(of("Finding one")["status"], "pending");
    assert_eq!(of("Draft two")["status"], "pending");
}

/// An unclear answer to plain Review's question is asked again: only `n` saves nothing.
#[test]
fn plain_review_asks_again_after_an_unclear_answer() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    write(
        queue.join("plain.items.json"),
        r#"{"items":[{"kind":"todo","description":"Send the plots"}]}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "retry"]));
    let asked = term.wait_until("go through them): ");
    assert!(
        asked.contains("Save 1 item? [Y/n/e] (y = yes, n = save nothing, e = go through them): "),
        "{asked}"
    );
    term.master().write_all(b"yess\n").unwrap();
    term.wait_until("Answer y, n or e.");
    term.master().write_all(b"y\n").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export().len(), 1);
}

/// In a window with room for only half of the keys, ↓ reaches the rest; every other key closes
/// the list and does nothing else.
#[test]
fn the_list_of_keys_scrolls_in_a_window_too_small_for_it() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Send draft"]);
    let mut term = Terminal::launch(env.cmd().arg("today"));
    term.wait_until("Send draft");
    term.resize(40, 12);
    // crossterm can hold a key back until the next one when it arrives together with a resize.
    term.wait_until("Send draft");
    term.master().write_all(b"?").unwrap();
    let top = term.wait_until("↑/↓ scroll");
    assert!(top.contains("Today · keys"), "{top}");
    assert!(!top.contains("Esc, q"), "{top}");
    // More presses than there are rows: it stops at the last one.
    for _ in 0..30 {
        term.master().write_all(b"\x1b[B").unwrap();
    }
    term.wait_until("Esc, q");
    term.master().write_all(b"d").unwrap();
    term.wait_until("Send draft");
    term.master().write_all(b"q").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["status"], "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shareable_copy_is_shown_before_it_is_written_and_only_y_writes_it() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": serde_json::json!({
                    "title": "Design discussion",
                    "summary": "We will meet next week.",
                    "key_decisions": ["Ship the parser first"]
                }).to_string()}}]
            })),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    write(env.repo.join("notes.txt"), "Schedule the next meeting.").unwrap();
    tokio::task::block_in_place(|| {
        let made = env
            .cmd()
            .args([
                "meeting",
                "--transcript",
                "notes.txt",
                "--no-tasks",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(made.status.success());
        let made: serde_json::Value = serde_json::from_slice(&made.stdout).unwrap();
        let id = made["meeting"]["id"].as_str().unwrap();
        let shared = env.repo.join("shared.md");
        let args = ["meeting", "share", "latest", "-o", "shared.md"];
        for (answer, writes) in [(&b"n\n"[..], false), (&b"y\n"[..], true)] {
            let mut term = Terminal::launch(env.cmd().args(args));
            let frame = term.wait_until("[y/N]");
            assert!(
                frame.contains("exactly as it will be written")
                    && frame.contains("Ship the parser first")
                    && frame.contains("Write it to ")
                    && frame.contains("paper-ablation/shared.md? [y/N]"),
                "{frame}"
            );
            let preview = &frame[frame.find("# Design discussion").expect("preview")..];
            assert!(!preview.contains(id), "{preview}");
            term.master().write_all(answer).unwrap();
            assert!(term.wait_exit().success());
            assert_eq!(shared.exists(), writes, "{answer:?}");
        }
        assert!(
            std::fs::read_to_string(&shared)
                .unwrap()
                .contains("- Ship the parser first\n")
        );
        std::fs::remove_file(&shared).unwrap();
        assert_ends_when_the_terminal_closes(&env, &args, "[y/N]");
        assert!(!shared.exists());
    });
}

/// Taskwarrior's export form of a local date and time, as the commit stores it.
fn exported(local: chrono::NaiveDateTime) -> String {
    local
        .and_local_timezone(chrono::Local)
        .unwrap()
        .with_timezone(&chrono::Utc)
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

/// Tab opens the selected card's fields in place. A date that the command line would refuse
/// keeps the field open with the reason; a valid one is saved and committed as typed.
#[test]
fn a_due_date_typed_into_a_card_is_checked_then_committed() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Send the plots","due":"2026-12-28"}"#,
        "Send the plots",
    );
    term.master().write_all(b"\t").unwrap();
    term.wait_until("project");
    // Tab to the due date, clear it (Ctrl+U), type something else and save.
    term.master().write_all(b"\t\x15someday\r").unwrap();
    // The error names the forms that work, after the refused value.
    term.wait_until_all(&["invalid date `someday`", "tomorrow"]);
    term.master().write_all(b"\x15tomorrow\r").unwrap();
    term.wait_until("· tomorrow");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tomorrow = chrono::Local::now().date_naive() + chrono::Days::new(1);
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0]["due"],
        exported(tomorrow.and_hms_opt(23, 59, 59).unwrap())
    );
}

/// In a window too small for the whole card, the field being typed in shows, under the first row
/// of its title.
#[test]
fn the_field_being_typed_in_stays_on_a_small_screen() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Write to the editor and ask whether the appendix with all of the ablation tables may stay in the main document or has to move to the supplement"}"#,
        "supplement",
    );
    term.resize(40, 10);
    // The first line of the smaller frame: keys count again once it is drawn.
    let mut shown = term.wait_until("1 of 1");
    // Tab opens the title; five more go to the last field.
    term.master()
        .write_all(b"\t\t\t\t\t\tcamera-ready")
        .unwrap();
    shown.push_str(&term.wait_until("camera-ready"));
    let last = &shown[shown.rfind("tags").unwrap_or_else(|| panic!("{shown:?}"))..];
    assert!(last.contains("camera-ready"), "{shown:?}");
    assert!(shown.contains("Write to the editor"), "{shown:?}");
    term.master().write_all(b"\r").unwrap();
    term.wait_until("[Enter] save");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let task = &env.export()[0];
    // The other tag is the repository's own.
    assert_eq!(
        task["tags"],
        serde_json::json!(["camera-ready", "research"])
    );
}

/// A skip, a change typed into another card and `u` work together: undo takes back the last
/// change only, and the summary says what will be saved.
#[test]
fn skips_and_card_edits_survive_each_other_and_u_takes_back_the_last() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"First draft"},{"kind":"todo","description":"Second draft"},{"kind":"todo","description":"Third draft"}"#,
        "Third draft",
    );
    // Skip the first card, then retitle the second and the third.
    term.master().write_all(b" ").unwrap();
    term.wait_until("save 2 of 3");
    term.master().write_all(b"j\t\x15Second plan\r").unwrap();
    term.wait_until("was “Second draft”");
    term.master().write_all(b"j\t\x15Third plan\r").unwrap();
    term.wait_until("was “Third draft”");
    term.master().write_all(b"u").unwrap();
    // The renderer rewrites only rows that changed, and the key bar still reads "save 2 of 3", so
    // it is not sent again; the tasks saved below show that the skip survived.
    term.wait_until_all(&["Undid the last change.", "Third draft"]);
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let mut titles: Vec<String> = env
        .export()
        .iter()
        .map(|task| task["description"].as_str().unwrap().to_string())
        .collect();
    titles.sort();
    assert_eq!(titles, ["Second plan", "Third draft"]);
}

/// A corrected name typed into a card is remembered only when `m` is pressed.
#[test]
fn m_remembers_a_spelling_corrected_in_a_card() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Fine-tune Laura on the benchmark"}"#,
        "Fine-tune Laura",
    );
    term.master()
        .write_all(b"\t\x15Fine-tune LoRA on the benchmark\r")
        .unwrap();
    term.wait_until("press m to remember the spelling");
    assert!(!env.state_dir.join("spellings.json").exists());
    term.master().write_all(b"m").unwrap();
    term.wait_until("Remembered “LoRA”");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let stored = std::fs::read_to_string(env.state_dir.join("spellings.json")).unwrap();
    assert!(stored.contains("\"LoRA\""), "{stored}");
    assert!(stored.contains("\"Laura\""), "{stored}");
}

/// Closing the terminal while a card's fields or the help are open ends Review like anywhere
/// else, without saving anything.
#[test]
fn closing_the_terminal_with_a_card_open_or_help_showing_ends_review() {
    if !task_installed() {
        return;
    }
    for keys in [&b"\t"[..], b"?"] {
        let env = IsolatedEnv::new("unused", "unused");
        let mut term = review_saved_items(
            &env,
            r#"{"kind":"todo","description":"Send the plots"}"#,
            "Send the plots",
        );
        term.master().write_all(keys).unwrap();
        term.wait_until(if keys == b"?" {
            "Review · keys"
        } else {
            "project"
        });
        term.hang_up();
        let status = term
            .exit_within(HANG_UP_EXIT)
            .expect("Review kept running after its terminal closed");
        assert_eq!(status.code(), Some(1), "{status}");
        assert!(env.export().is_empty());
    }
}

/// The transcript goes with new tasks without a word; after a skip it stays off the other tasks,
/// which Review then says, and so it is in Taskwarrior.
#[tokio::test(flavor = "multi_thread")]
async fn review_says_when_the_transcript_is_left_off_and_a_skip_does_that() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content":
                    r#"{"items":[{"kind":"todo","description":"Send the draft"},{"kind":"todo","description":"Book the room"}]}"#
                }}]
            })),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(
            env.cmd()
                .args(["text", "send the draft and book the room for friday"]),
        );
        let usual = term.wait_until("[Enter] save");
        assert!(!usual.contains("The transcript"), "{usual}");
        term.master().write_all(b" ").unwrap();
        term.wait_until("Your words are not attached: they may mention the skipped item.");
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    });
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Book the room");
    assert!(tasks[0].get("annotations").is_none(), "{:?}", tasks[0]);
}

/// `--clipboard` shows the clipboard in Review, says it goes with the new tasks, and the
/// commit attaches it as a note. The model never sees it.
#[tokio::test(flavor = "multi_thread")]
async fn the_clipboard_is_shown_in_review_then_attached_and_never_sent_to_the_model() {
    if !task_installed() {
        return;
    }
    let llm = reply_to_the_reviewers_llm().await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let paste = env.clipboard_command("see https://example.org/review-42\n\x1b[31msecond line\n");
    tokio::task::block_in_place(|| {
        let mut term =
            Terminal::launch(env.cmd().env("TASKVOICE_CLIPBOARD_COMMAND", &paste).args([
                "text",
                "--clipboard",
                "reply to the reviewers",
            ]));
        term.wait_until_all(&[
            "clipboard: see https://example.org/review-42 second line",
            "The clipboard text is attached",
        ]);
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    });
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    let notes: Vec<&str> = tasks[0]["annotations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["description"].as_str().unwrap())
        .collect();
    assert!(
        notes.contains(&"clipboard: see https://example.org/review-42 second line"),
        "{notes:?}"
    );
    for request in llm.received_requests().await.unwrap() {
        let body = String::from_utf8_lossy(&request.body);
        assert!(
            !body.contains("review-42"),
            "the model saw the clipboard: {body}"
        );
    }
}

/// Words saved for `retry` before their commit keep the `--clipboard` text: `retry` shows it in
/// Review and attaches it; `retry --yes`, which skips Review, leaves the capture queued.
#[tokio::test(flavor = "multi_thread")]
async fn words_saved_for_retry_keep_their_clipboard_text_until_review_shows_it() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let paste = env.clipboard_command("see https://example.org/review-42\n");
    let save_for_later = |words: &str| {
        let mut term =
            Terminal::launch(env.cmd().env("TASKVOICE_CLIPBOARD_COMMAND", &paste).args([
                "text",
                "--clipboard",
                words,
            ]));
        term.wait_until("[s] keep in the inbox");
        term.master().write_all(b"s").unwrap();
        let (status, output) = term.output_until_exit();
        assert_eq!(status.code(), Some(1), "{output:?}");
        assert!(output.contains("Kept in the inbox"), "{output:?}");
    };
    tokio::task::block_in_place(|| save_for_later("reply to the reviewers"));
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let meta = env.failed_meta(&saved[0]);
    assert_eq!(
        meta["clipboard"], "see https://example.org/review-42",
        "{meta}"
    );

    let llm = reply_to_the_reviewers_llm().await;
    let model = format!("{}/v1", llm.uri());
    tokio::task::block_in_place(|| {
        let mut term =
            Terminal::launch(env.cmd().env("TASKVOICE_LLM_BASE_URL", &model).arg("retry"));
        term.wait_until_all(&[
            "clipboard: see https://example.org/review-42",
            "The clipboard text is attached",
        ]);
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    });
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(
        tasks[0]["annotations"]
            .to_string()
            .contains("clipboard: see https://example.org/review-42"),
        "{tasks:?}"
    );
    assert!(env.failed_captures().is_empty());
    for request in llm.received_requests().await.unwrap() {
        assert!(!String::from_utf8_lossy(&request.body).contains("review-42"));
    }

    tokio::task::block_in_place(|| save_for_later("reply to the editor"));
    let out = env
        .cmd()
        .env("TASKVOICE_LLM_BASE_URL", &model)
        .args(["retry", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let name = saved[0].file_name().unwrap().to_str().unwrap();
    assert!(
        stderr.contains(&format!("run `taskvoice inbox {name}` without `--yes`")),
        "{stderr}"
    );
    assert!(!stderr.contains("review-42"), "{stderr}");
    assert_eq!(env.export().len(), 1, "nothing was written");

    // The advice works: the text is still there for Review to attach.
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(
            env.cmd()
                .env("TASKVOICE_LLM_BASE_URL", &model)
                .args(["inbox", name]),
        );
        term.wait_until("The clipboard text is attached");
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    });
    let tasks = env.export();
    let with_text = tasks
        .iter()
        .filter(|task| task["annotations"].to_string().contains("review-42"));
    assert_eq!(with_text.count(), 2, "{tasks:?}");
    assert!(env.failed_captures().is_empty());
}

/// An LLM endpoint that proposes one task, "Reply to the reviewers".
async fn reply_to_the_reviewers_llm() -> wiremock::MockServer {
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content":
                    r#"{"items":[{"kind":"todo","description":"Reply to the reviewers"}]}"#
                }}]
            })),
        )
        .mount(&llm)
        .await;
    llm
}

/// Plain Review prints the tidied clipboard text before it asks, and Enter
/// attaches it to the new task.
#[tokio::test(flavor = "multi_thread")]
async fn plain_review_shows_the_clipboard_before_it_is_attached() {
    if !task_installed() {
        return;
    }
    let llm = reply_to_the_reviewers_llm().await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let paste = env.clipboard_command("see https://example.org/review-42\n\x1b[31msecond line\n");
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(
            env.cmd()
                .env("TASKVOICE_CLIPBOARD_COMMAND", &paste)
                .env("TASKVOICE_PLAIN", "1")
                .args(["text", "--clipboard", "reply to the reviewers"]),
        );
        let frame = term.wait_until("[Y/n/e]");
        assert!(
            frame.contains("Clipboard: see https://example.org/review-42 second line"),
            "{frame}"
        );
        assert!(frame.contains("The clipboard text is attached"), "{frame}");
        assert!(
            !frame.contains('\x1b'),
            "no colour or cursor codes: {frame:?}"
        );
        term.master().write_all(b"\n").unwrap();
        assert!(term.wait_exit().success());
    });
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(
        tasks[0]["annotations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["description"]
                == "clipboard: see https://example.org/review-42 second line"),
        "{tasks:?}"
    );
}

/// `a` turns a new item that looks like an open task into a note on that task; the commit
/// adds the note instead of a new task, and `undo` takes it back like any other change.
#[test]
fn a_adds_a_new_item_to_the_matching_open_task_as_a_note() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&[
        "add",
        "project:paper.ablation",
        "Rerun the baseline on the new data split",
    ]);
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Rerun the baseline with seed 42"}"#,
        "similar to open #1",
    );
    term.master().write_all(b"a").unwrap();
    term.wait_until("added to #1 as a note instead of a new task");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(
        tasks[0]["annotations"][0]["description"],
        "Rerun the baseline with seed 42"
    );
    let undo = env.cmd().args(["undo", "--json"]).output().unwrap();
    assert!(undo.status.success(), "{undo:?}");
    assert!(env.export()[0].get("annotations").is_none());
}

/// Pressed twice, `a` makes the item a change to the matching open task: its title and dates
/// go to that task, and no new task is created.
#[test]
fn a_twice_updates_the_matching_open_task_instead() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&[
        "add",
        "project:paper.ablation",
        "Rerun the baseline on the new data split",
    ]);
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"Rerun the baseline with seed 42","priority":"H"}"#,
        "similar to open #1",
    );
    term.master().write_all(b"a").unwrap();
    term.wait_until("added to #1");
    term.master().write_all(b"a").unwrap();
    term.wait_until("changes #1 instead of a new task");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["description"], "Rerun the baseline with seed 42");
    assert_eq!(tasks[0]["priority"], "H");
}

/// The editor gets the skip marks, and cards that come back unchanged keep their skip
/// and the changes made in Review; `u` brings back the cards from before the editor.
#[test]
fn the_editor_round_trip_keeps_skips_and_card_changes() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    write(
        env.repo.join("editor.sh"),
        "grep -q 'skip = true' \"$1\" || exit 1\n\
         sed 's/Third draft/Third final/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    let mut term = review_saved_items(
        &env,
        r#"{"kind":"todo","description":"First draft"},{"kind":"todo","description":"Second draft"},{"kind":"todo","description":"Third draft"}"#,
        "Third draft",
    );
    term.master().write_all(b" ").unwrap();
    term.wait_until("save 2 of 3");
    term.master().write_all(b"j\t\x15Second plan\r").unwrap();
    term.wait_until("was “Second draft”");
    term.master().write_all(b"E").unwrap();
    let back = term.wait_until("Third final");
    assert!(back.contains("was “Second draft”"), "{back}");
    term.master().write_all(b"u").unwrap();
    term.wait_until("Third draft");
    term.master().write_all(b"E").unwrap();
    term.wait_until("Third final");
    term.master().write_all(b"\r").unwrap();
    assert!(term.wait_exit().success());
    let mut titles: Vec<String> = env
        .export()
        .iter()
        .map(|task| task["description"].as_str().unwrap().to_string())
        .collect();
    titles.sort();
    assert_eq!(titles, ["Second plan", "Third final"]);
}

/// `TASKVOICE_PLAIN` makes `--plain` permanent. Plain Review shows the
/// cards' labels and dates, and Enter alone still commits every item.
#[test]
fn plain_review_reads_like_the_cards_and_enter_still_commits_everything() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    write(
        queue.join("plain.items.json"),
        r#"{"items":[{"kind":"todo","description":"Send the plots","due":"2026-12-28","priority":"M"},{"kind":"finding","description":"Rank 16 matched"}]}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().arg("retry").env("TASKVOICE_PLAIN", "1"));
    let frame = term.wait_until("[Y/n/e]");
    assert!(frame.contains("1. TASK  Send the plots"), "{frame}");
    assert!(frame.contains("due:Mon Dec 28"), "{frame}");
    assert!(!frame.contains("2026-12-28"), "{frame}");
    assert!(frame.contains("2. FINDING  Rank 16 matched"), "{frame}");
    assert!(frame.contains("Save 2 items?"), "{frame}");
    assert!(
        !frame.contains('\x1b'),
        "no colour or cursor codes: {frame:?}"
    );
    term.master().write_all(b"\n").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export().len(), 2);
}

/// `e` at the plain prompt walks through the items: keep, skip, or change each field
/// with the same date parser as everywhere; a refused date is asked for again.
#[test]
fn e_in_plain_review_walks_the_items_to_skip_or_change_them() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    create_dir_all(&queue).unwrap();
    write(
        queue.join("plain.items.json"),
        r#"{"items":[{"kind":"todo","description":"Send the plots","due":"2026-12-28"},{"kind":"todo","description":"Book a room"}]}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "retry"]));
    term.wait_until("[Y/n/e]");
    term.master().write_all(b"e\n").unwrap();
    term.wait_until("Keep it? [Y/n/e]");
    term.master().write_all(b"e\n").unwrap();
    term.wait_until("title [Send the plots]");
    term.master().write_all(b"\n").unwrap();
    term.wait_until("due [2026-12-28]");
    term.master().write_all(b"someday\n").unwrap();
    term.wait_until("invalid date `someday`");
    term.master().write_all(b"tomorrow\n").unwrap();
    for field in ["wait [none]", "priority [none]", "project [", "tags [none]"] {
        term.wait_until(field);
        term.master().write_all(b"\n").unwrap();
    }
    term.wait_until("2/2 TASK  Book a room");
    term.master().write_all(b"n\n").unwrap();
    let summary = term.wait_until("Save 1 item? [Y/n/e]");
    assert!(
        summary.contains("2. (skipped) TASK  Book a room"),
        "{summary}"
    );
    term.master().write_all(b"y\n").unwrap();
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    let tomorrow = chrono::Local::now().date_naive() + chrono::Days::new(1);
    assert_eq!(
        tasks[0]["due"],
        exported(tomorrow.and_hms_opt(23, 59, 59).unwrap())
    );
}

/// When the model's reply stays unusable, the question what to do with the words names the
/// settings that usually fix that.
#[tokio::test(flavor = "multi_thread")]
async fn the_single_task_fallback_names_the_settings_that_fix_it() {
    if !task_installed() {
        return;
    }
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "I would rather chat about it."}}]
            })),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["text", "send the draft"]));
        // First the question what to do with the words; Enter reviews them.
        let asked = words_on(&term.wait_until("[r] try again"));
        for said in [
            "The language model's reply could not be used",
            "llm.disable_thinking = true",
            "llm.response_format = \"json_schema\"",
        ] {
            assert!(asked.contains(said), "{asked}");
        }
        term.master().write_all(b"\r").unwrap();
        // Review does not say it a second time.
        let reviewed = term.wait_until("[Enter] save");
        let review = reviewed.rsplit("Your words are here").next().unwrap();
        assert!(!review.contains("llm."), "{review}");
        term.master().write_all(b"\x03").unwrap();
        assert_eq!(term.wait_exit().code(), Some(0));
    });
    assert!(env.export().is_empty());
}

#[test]
fn words_typed_as_a_command_become_a_text_capture_only_after_yes() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );

    // No: nothing is captured or sent.
    let mut term = Terminal::launch(env.cmd().arg("Email reviewers by Friday"));
    term.wait_until("\"Email reviewers by Friday\" is not a command");
    term.master().write_all(b"n\r").unwrap();
    let (status, output) = term.output_until_exit();
    assert_eq!(status.code(), Some(2), "{output:?}");
    assert!(output.contains("Nothing was captured"), "{output:?}");

    // Unquoted words that resemble a command get the question too, and it names the command.
    let mut term = Terminal::launch(env.cmd().args(["send", "the", "draft"]));
    let asked = term.wait_until("[Y/n]");
    assert!(asked.contains("(the closest is `standup`)"), "{asked:?}");
    term.master().write_all(b"n\r").unwrap();
    assert_eq!(term.wait_exit().code(), Some(2));

    // A closed terminal at the question declines too.
    let mut term = Terminal::launch(env.cmd().arg("Email reviewers by Friday"));
    term.wait_until("[Y/n]");
    term.hang_up();
    let status = term
        .exit_within(HANG_UP_EXIT)
        .expect("the question ends when its terminal closes");
    // Ended by the hang-up signal itself: nothing was started that needs saving.
    assert!(!status.success(), "{status}");
    assert!(env.export().is_empty());

    // Enter: the words go to `taskvoice text` and its Review.
    let mut term = Terminal::launch(env.cmd().arg("Email reviewers by Friday"));
    term.wait_until("[Y/n]");
    term.master().write_all(b"\r").unwrap();
    term.wait_until("[Enter] review as one task");
    term.master().write_all(b"\r").unwrap();
    term.wait_until("Your words are here");
    term.master().write_all(b"\r").unwrap();
    term.wait_until("saved word for word");
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Email reviewers by Friday");
}

/// `args` say `sentence` on one line in a pipe, and broken between words in a narrow window.
/// Lines to copy (a command, a path) stay whole.
fn assert_wraps_only_in_a_terminal(env: &IsolatedEnv, args: &[&str], sentence: &str) {
    let piped = env.cmd().args(args).output().unwrap();
    let text = [piped.stdout, piped.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(text.contains(sentence), "{args:?}: {text}");

    let mut cmd = env.cmd();
    cmd.env("NO_COLOR", "1").args(args);
    let shown = Terminal::launch_sized(&mut cmd, true, 40, 24).read_to_end();
    // `doctor` draws its progress first and shows the cursor again before its report.
    let shown = shown.rsplit("\x1b[?25h").next().unwrap();
    assert!(!shown.contains(sentence), "{args:?}: {shown}");
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words(shown).contains(sentence), "{args:?}: {shown}");
    for line in shown.lines() {
        assert!(
            line.chars().count() <= 40
                || line.contains(['/', '`'])
                || line.trim_start().starts_with("taskvoice "),
            "{args:?}: {line:?}"
        );
    }
}

#[test]
fn settings_checks_and_setups_wrap_at_words_only_in_a_terminal() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    std::fs::remove_file(env.repo.join(".taskvoice.toml")).unwrap();
    for (args, sentence) in [
        (
            &["trust"][..],
            "A repository needs one only for settings of its own",
        ),
        (
            &["install"],
            "Its setup is printed; only `--apply` changes a file.",
        ),
        (
            &["install", "hotkey"],
            "press it once to start, again to stop and save.",
        ),
        (
            &["config", "set", "llm.modle", "x"],
            "`taskvoice config example` lists them all",
        ),
        (
            &["doctor", "--skip-mic", "--skip-llm"],
            "start your local server, or correct the port in",
        ),
    ] {
        assert_wraps_only_in_a_terminal(&env, args, sentence);
    }
}

/// So do the reports about tasks.
#[test]
fn reports_about_tasks_wrap_at_words_only_in_a_terminal() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let title = "Compare the tokenizer outputs on the held-out split";
    let run = |args: &[&str]| assert!(env.cmd().args(args).status().unwrap().success(), "{args:?}");
    run(&["add", title]);
    run(&["pause", "Baseline passed; next, look at the rare words"]);
    run(&[
        "spellings",
        "add",
        "FlashAttention",
        "--heard",
        "flash a tension",
    ]);
    let undone = format!("delete task: {title}");
    for (args, sentence) in [
        (
            &["undo", "--dry-run"][..],
            "Preview: undo would revert 1 change from `taskvoice add`",
        ),
        (&["undo", "--dry-run"], &undone),
        (&["resume"], "Baseline passed; next, look at the rare words"),
        (
            &["spellings"],
            "✓ marks the spellings captures here send with the vocabulary.",
        ),
        (
            &["findings", "warm-up"],
            "No finding in paper.ablation matches “warm-up”.",
        ),
        (
            &["findings"],
            "No findings in paper.ablation. Say or type what you learned",
        ),
        (
            &["triage"],
            "No open task in paper.ablation has been untouched for",
        ),
        (
            &["meeting", "list"],
            "No meetings recorded in paper.ablation. Start one with",
        ),
        (&["done", "compare", "invoice", "--yes"], title),
    ] {
        assert_wraps_only_in_a_terminal(&env, args, sentence);
    }
}

/// The practice folders `taskvoice try` has in `temp`.
fn practice_folders(temp: &std::path::Path) -> usize {
    std::fs::read_dir(temp)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("taskvoice-try-")
        })
        .count()
}

/// `taskvoice try` opens the normal Review on practice tasks, saves, undoes, and leaves
/// nothing behind: no practice folder, and the user's own tasks and state are unchanged.
#[test]
fn try_tours_review_and_undo_on_practice_tasks_and_leaves_nothing_behind() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    env.task(&["add", "My own task"]);
    let before = env.export();
    let temp = tempfile::TempDir::new().unwrap();

    let mut term = Terminal::launch(env.cmd().env("TMPDIR", temp.path()).arg("try"));
    term.wait_until_all(&[
        "Your own tasks and settings stay untouched",
        "Fix the tokenizer test",
        // The word the key bar uses.
        "Enter saves it all",
        "[Enter] save",
    ]);
    assert_eq!(practice_folders(temp.path()), 1);
    term.master().write_all(b"\r").unwrap();
    term.wait_until("Undo this one now?");
    term.master().write_all(b"\r").unwrap();
    // The tour's example is spoken, not typed.
    term.wait_until_all(&[
        "Reverted 3 changes from your voice capture",
        "That was the tour",
        // It ends with what works without any server.
        "taskvoice add \"",
        "taskvoice today",
    ]);
    assert!(term.wait_exit().success());

    assert_eq!(practice_folders(temp.path()), 0);
    assert_eq!(env.export(), before);
    assert!(!env.state_dir.join("history.jsonl").exists());
}

/// Ctrl+C in Review, or a closed terminal (with or without SIGHUP, or with the shell
/// that owns it), ends the tour, and its practice folder goes with it.
#[test]
fn try_ends_on_ctrl_c_or_a_closed_terminal_without_leaving_its_practice_folder() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    env.task(&["add", "My own task"]);
    let before = env.export();
    let temp = tempfile::TempDir::new().unwrap();
    let command = || {
        let mut cmd = env.cmd();
        cmd.env("TMPDIR", temp.path()).arg("try");
        cmd
    };

    let mut term = Terminal::launch(&mut command());
    term.wait_until("[Enter] save");
    term.master().write_all(b"\x03").unwrap();
    term.wait_until("That was the tour");
    assert!(term.wait_exit().success());
    assert_eq!(practice_folders(temp.path()), 0);

    for controlling in [true, false] {
        let mut term = Terminal::launch_with(&mut command(), controlling);
        term.wait_until("[Enter] save");
        term.hang_up();
        let status = term
            .exit_within(HANG_UP_EXIT)
            .expect("`try` ends when its terminal closes");
        assert_eq!(status.code(), Some(1), "controlling: {controlling}");
        assert_eq!(practice_folders(temp.path()), 0);
    }

    let (mut term, ended) = Terminal::launch_in_shell(&command());
    term.wait_until("[Enter] save");
    term.hang_up();
    let mut fd = libc::pollfd {
        fd: ended.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll references a single live pollfd for the call.
    let ready = unsafe { libc::poll(&mut fd, 1, HANG_UP_EXIT.as_millis() as i32) };
    assert_eq!(
        ready, 1,
        "`try` kept running after its terminal and shell were gone"
    );
    assert_eq!(practice_folders(temp.path()), 0);
    assert_eq!(env.export(), before);
}

/// A language model that answers every request with `reply`, and an environment that uses it.
async fn env_with_model_reply(reply: &str) -> (IsolatedEnv, wiremock::MockServer) {
    let llm = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(support::chat_reply(reply)),
        )
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    (env, llm)
}

/// Words without a task are no failure of the model: the question says so, offers no "keep for
/// later" (asking again would give the same answer) and explains a request that cannot be done.
#[tokio::test(flavor = "multi_thread")]
async fn words_without_a_task_are_not_shown_as_an_error() {
    if !task_installed() {
        return;
    }
    let (env, _llm) = env_with_model_reply(r#"{"items":[]}"#).await;
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["text", "thank you very much"]));
        let asked = words_on(&term.wait_until("[Enter]"));
        assert!(
            asked.contains("No task or finding in these words."),
            "{asked}"
        );
        for useless in ["[r]", "[s]", "doctor"] {
            assert!(!asked.contains(useless), "{useless}: {asked}");
        }
        term.master().write_all(b"\x1b").unwrap();
        assert!(term.wait_exit().success());
    });
    assert!(env.export().is_empty() && env.failed_captures().is_empty());

    let (env, _llm) = env_with_model_reply(
        r#"{"items":[{"kind":"delete","description":"delete the room task"}]}"#,
    )
    .await;
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(env.cmd().args(["text", "delete the room task"]));
        let asked = words_on(&term.wait_until("[Enter]"));
        assert!(
            asked.contains("taskvoice does not delete by voice. Press x in `taskvoice today`."),
            "{asked}"
        );
        term.master().write_all(b"\x1b").unwrap();
        assert!(term.wait_exit().success());
    });
    assert!(env.export().is_empty());
}

/// Review says what was left out, and an edit shows the task's old value beside the new one.
#[tokio::test(flavor = "multi_thread")]
async fn review_names_what_was_left_out_and_shows_an_edits_old_value() {
    if !task_installed() {
        return;
    }
    let (env, _llm) = env_with_model_reply(
        r#"{"items":[
            {"kind":"update","target":"1","priority":"H"},
            {"kind":"done","target":"99","description":"close the ticket"}
        ]}"#,
    )
    .await;
    env.task(&[
        "add",
        "project:paper.ablation",
        "priority:L",
        "Book the room",
    ]);
    tokio::task::block_in_place(|| {
        for plain in [false, true] {
            let mut cmd = env.cmd();
            cmd.args(["text", "raise the room"]);
            if plain {
                cmd.arg("--plain");
            }
            let mut term = Terminal::launch(&mut cmd);
            let review = words_on(&term.wait_until(if plain { "[Y/n/e]" } else { "[Enter]" }));
            assert!(review.contains("P:L → H"), "{review}");
            assert!(
                review.contains("“close the ticket”: no open task matches."),
                "{review}"
            );
            if plain {
                term.master().write_all(b"n\n").unwrap();
            } else {
                term.master().write_all(b"\x1b").unwrap();
                term.wait_until("[y] yes");
                term.master().write_all(b"y").unwrap();
            }
            assert!(term.wait_exit().success());
        }
    });
    assert_eq!(env.export()[0]["priority"], "L");
}

/// With `meeting.my_name`, tasks for other people begin skipped, Space brings one back, and
/// `--yes` leaves them out and names them.
#[tokio::test(flavor = "multi_thread")]
async fn other_peoples_meeting_tasks_begin_skipped() {
    if !task_installed() {
        return;
    }
    let (env, _llm) = env_with_model_reply(
        r#"{"title":"Sync","summary":"We split the work.","items":[
            {"kind":"todo","description":"[Ana] Send the draft"},
            {"kind":"todo","description":"[Ben] Check the split"}
        ]}"#,
    )
    .await;
    write(
        env.repo.join("notes.txt"),
        "Ana sends the draft, Ben checks.",
    )
    .unwrap();
    let args = ["meeting", "--transcript", "notes.txt"];
    let meeting = || {
        let mut cmd = env.cmd();
        cmd.env("TASKVOICE_MEETING_MY_NAME", "Ana").args(args);
        cmd
    };
    let saved = || {
        let mut saved: Vec<String> = env
            .export()
            .iter()
            .map(|task| task["description"].as_str().unwrap().to_string())
            .collect();
        saved.sort();
        saved
    };
    tokio::task::block_in_place(|| {
        let mut term = Terminal::launch(&mut meeting());
        let review = words_on(&term.wait_until("[Esc] leave"));
        assert!(review.contains("save 1 of 2"), "{review}");
        assert!(
            review.contains("Tasks for people other than Ana start skipped"),
            "{review}"
        );
        term.master().write_all(b"\r").unwrap();
        assert!(term.wait_exit().success());
    });
    assert_eq!(saved(), ["[Ana] Send the draft"]);

    let out = meeting().arg("--yes").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("Left out, for someone else: [Ben] Check the split"),
        "{stderr}"
    );
    assert_eq!(saved(), ["[Ana] Send the draft", "[Ana] Send the draft"]);

    // Without a name every task is proposed alike.
    let out = env.cmd().args(args).arg("--yes").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(saved().len(), 4);
}

/// Opening an inbox entry repeats what was left out when it was queued. Entries written before
/// that field existed still open.
#[test]
fn an_inbox_entry_says_what_was_left_out() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    queue_in_inbox(
        &env,
        "20261222-091500-000-aaaaaa",
        r#""source": "hotkey", "transcript": "delete the room task",
        "items": [{"kind": "todo", "description": "delete the room task"}],
        "left_out": [{"words": "delete the room task", "reason": "delete_unsupported"}]"#,
    );
    let mut term = Terminal::launch(env.cmd().args(["--plain", "--no-notify", "inbox"]));
    let frame = words_on(&term.wait_until("[Y/n/e]"));
    assert!(
        frame.contains("taskvoice does not delete by voice. Press x in `taskvoice today`."),
        "{frame}"
    );
    term.master().write_all(b"n\n").unwrap();
    assert!(term.wait_exit().success());
}
