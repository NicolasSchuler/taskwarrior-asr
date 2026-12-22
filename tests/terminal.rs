//! Exercise the real event and signal paths on a bounded pseudo-terminal.
#![cfg(unix)]
mod support;
use std::fs::{File, create_dir_all, write};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};
use support::{IsolatedEnv, task_installed};

struct Terminal {
    master: Option<File>,
    child: Child,
}

impl Terminal {
    fn launch(cmd: &mut Command) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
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
        assert_eq!(result, 0);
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
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        Self {
            master: Some(master),
            child,
        }
    }

    fn master(&mut self) -> &mut File {
        self.master.as_mut().expect("master pty open")
    }

    fn wait_until(&mut self, needle: &str) -> String {
        let mut output = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) {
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
                Ok(n) => output.extend_from_slice(&buf[..n]),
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

    fn wait_exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            // Drain unread PTY output so macOS `ttyclose()` never blocks a session leader
            // waiting for its controlling terminal buffer to empty on exit.
            if let Some(master) = self.master.as_mut() {
                let mut fd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: poll references a single live pollfd for the call.
                if unsafe { libc::poll(&mut fd, 1, 10) } > 0 && (fd.revents & libc::POLLIN) != 0 {
                    let mut buf = [0; 4096];
                    let _ = master.read(&mut buf);
                    continue;
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "child ignored termination"
            );
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Close the master side before waiting so an exiting child cannot stall in `ttyclose()`.
        drop(self.master.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    term.master().write_all(b"e").unwrap();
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
    term.master().write_all(b"jx\r").unwrap();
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

/// UX-17: when the LLM is down, Review still offers the raw words as one task, explained in one
/// line that fits an 80-column terminal, and the receipt says the task holds them word for word.
#[test]
fn review_offers_the_raw_words_in_one_line_when_the_llm_is_unreachable() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let mut term = Terminal::launch(env.cmd().args(["text", "Email reviewers by Friday"]));
    let notice = "LLM unreachable (127.0.0.1:9): kept your words as one task · [e] edit";
    let screen = term.wait_until(notice);
    assert!(!screen.contains("LLM structuring failed"), "{screen:?}");
    assert!("  ⚠ ".chars().count() + notice.chars().count() <= 80);
    term.master().write_all(b"\r").unwrap();
    let receipt = term.wait_until("saved word for word");
    assert!(!receipt.contains("fallback"), "{receipt:?}");
    assert!(term.wait_exit().success());
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["description"], "Email reviewers by Friday");
    assert!(env.failed_captures().is_empty());
}

#[test]
fn triage_promotes_the_selected_task_reports_the_action_and_allows_undo() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Revisit baseline"]);
    let mut term = Terminal::launch(env.cmd().args(["triage", "--stale-days", "0"]));
    term.wait_until("Revisit baseline");
    term.master().write_all(b"p").unwrap();
    term.wait_until("1 promoted");
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["priority"], "H");
    let undo = env
        .cmd()
        .args(["undo", "--json", "--yes"])
        .output()
        .unwrap();
    assert!(undo.status.success(), "{undo:?}");
    assert!(env.export()[0].get("priority").is_none());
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
        r#"{"items":[{"kind":"todo","description":"cancel this"}]}"#,
    )
    .unwrap();
    let mut term = Terminal::launch(env.cmd().args(["--plain", "retry"]));
    term.wait_until("Commit?");
    // SAFETY: signal only our unreaped child.
    assert_eq!(
        unsafe { libc::kill(term.child.id() as i32, libc::SIGTERM) },
        0
    );
    std::thread::sleep(Duration::from_millis(150));
    let _ = term.master().write_all(b"\n");
    assert_eq!(term.wait_exit().code(), Some(1));
    assert!(path.exists());
    assert!(env.export().is_empty());
}

#[test]
fn wrapped_today_selection_is_visible_and_completion_adds_no_note() {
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
    let deadline = Instant::now() + Duration::from_secs(8);
    while !queue.join("locked.items.json.committing").exists() {
        assert!(Instant::now() < deadline, "retry did not claim input");
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: this PID belongs to our unreaped child.
    assert_eq!(
        unsafe { libc::kill(term.child.id() as i32, libc::SIGTERM) },
        0
    );
    std::thread::sleep(Duration::from_millis(200));
    drop(guard);
    assert_eq!(term.wait_exit().code(), Some(1));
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
    let size = libc::winsize {
        ws_row: 4,
        ws_col: 48,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: this is the test's own open PTY and a valid window size.
    assert_eq!(
        unsafe { libc::ioctl(term.master().as_raw_fd(), libc::TIOCSWINSZ, &size) },
        0
    );
    term.wait_until("Enlarge terminal to act");
    term.master().write_all(b"dq").unwrap();
    assert!(term.wait_exit().success());
    assert_eq!(env.export()[0]["status"], "pending");
}
