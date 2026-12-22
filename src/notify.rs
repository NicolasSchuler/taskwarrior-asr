//! Desktop notifications.
//!
//! A desktop notification goes to one [`Notifier`]: Kitty OSC 99 when running in Kitty outside
//! tmux, otherwise `osascript` on macOS or `notify-send` on Linux (nothing on other systems). They
//! are best effort: a missing backend or a failing notifier is ignored, and the notifier process is
//! never waited for on the caller's thread. Title and body are flattened to one line and truncated
//! before they reach any backend, and escaped for AppleScript or Pango markup as the backend
//! requires.
//!
//! Summaries never carry task text or transcripts unless the user opted in with
//! `behavior.notify_task_text`: a notification can end up in the system's notification history.

use std::process::{Command, Stdio};

use uuid::Uuid;

use crate::capture_commit::CaptureCommitFailure;
use crate::domain::CommittedKind;
use crate::history::CommittedItem;
use crate::kitty;

/// Longest notification title, in characters (an ellipsis replaces the excess).
const MAX_NOTIFICATION_TITLE_CHARS: usize = 120;
/// Longest notification body, in characters (an ellipsis replaces the excess).
const MAX_NOTIFICATION_BODY_CHARS: usize = 240;
/// Committed items listed in a summary notification; the rest are counted as `(+N more)`.
const MAX_NOTIFIED_ITEMS: usize = 4;

/// The notifier that takes a desktop notification: one closed set, so a new backend is one
/// variant here and every caller (captures, `doctor --notify`) gets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notifier {
    /// Kitty's own notifications (OSC 99), written to the terminal.
    Kitty,
    /// `osascript`, which macOS lists as Script Editor in its notification settings.
    Osascript,
    /// `notify-send`.
    NotifySend,
}

impl Notifier {
    /// The system notifier used when Kitty does not take a notification, if this system has one.
    fn system() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::Osascript)
        } else if cfg!(target_os = "linux") {
            Some(Self::NotifySend)
        } else {
            None
        }
    }

    /// Send through Kitty, if this runs in Kitty outside tmux.
    fn try_kitty(title: &str, body: &str) -> bool {
        let id = format!("tv-{}", &Uuid::new_v4().simple().to_string()[..8]);
        kitty::send_osc99_notification(&id, title, body)
    }

    /// The program and arguments that show `title` and `body` with this notifier; `None` for
    /// Kitty, which is written to the terminal instead.
    fn command(self, title: &str, body: &str) -> Option<(&'static str, Vec<String>)> {
        match self {
            Self::Kitty => None,
            Self::Osascript => Some((
                "osascript",
                vec![
                    "-e".into(),
                    format!(
                        "display notification \"{}\" with title \"{}\"",
                        escape_applescript(body),
                        escape_applescript(title)
                    ),
                ],
            )),
            Self::NotifySend => Some((
                "notify-send",
                vec![
                    "--app-name=taskvoice".into(),
                    "--".into(),
                    title.into(),
                    escape_pango_markup(body),
                ],
            )),
        }
    }
}

/// Send a desktop notification, preferring Kitty OSC 99 (outside tmux) and falling back to the
/// OS notifier. Does nothing when `enabled` is false or no notification backend is available.
pub fn send_notification(enabled: bool, title: &str, body: &str) {
    if !enabled {
        return;
    }
    let safe_title = truncate_notification_text(title, MAX_NOTIFICATION_TITLE_CHARS);
    let safe_body = truncate_notification_text(body, MAX_NOTIFICATION_BODY_CHARS);
    if Notifier::try_kitty(&safe_title, &safe_body) {
        return;
    }
    let Some((program, args)) =
        Notifier::system().and_then(|notifier| notifier.command(&safe_title, &safe_body))
    else {
        return;
    };
    spawn_and_forget(Command::new(program).args(&args));
}

/// Start `cmd` with no input or output and reap it on a thread of its own, never waiting for it
/// here. Failing to start is ignored.
fn spawn_and_forget(cmd: &mut Command) {
    if let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Send one notification the way captures do and wait for the notifier's answer, for
/// `doctor --notify`. `Err` says why none could be sent. Whether it was shown cannot be known:
/// the system may still hide it.
pub fn send_test_notification(title: &str, body: &str) -> Result<Notifier, String> {
    if Notifier::try_kitty(title, body) {
        return Ok(Notifier::Kitty);
    }
    let Some(notifier) = Notifier::system() else {
        return Err("this system has no notifier taskvoice can use".into());
    };
    let Some((program, args)) = notifier.command(title, body) else {
        return Err("this system has no notifier taskvoice can use".into());
    };
    match Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(notifier),
        Ok(status) => Err(format!("`{program}` failed ({status})")),
        Err(err) => Err(format!("could not run `{program}` ({err})")),
    }
}

/// The marker a notification shows for a committed item: its kind and task number.
fn item_marker(item: &CommittedItem) -> String {
    let (symbol, fallback) = match item.kind {
        CommittedKind::Todo => ("#", "+todo"),
        CommittedKind::Finding => return "◆".to_string(),
        CommittedKind::Complete => ("✓#", "✓"),
        CommittedKind::Update => ("✎#", "✎"),
        CommittedKind::Annotate => ("📝#", "📝"),
        CommittedKind::Start => ("▶#", "▶"),
        CommittedKind::Stop => ("■#", "■"),
        CommittedKind::Snooze => ("⏸#", "⏸"),
        CommittedKind::Delete => ("✗#", "✗"),
    };
    item.id
        .map(|id| format!("{symbol}{id}"))
        .unwrap_or_else(|| fallback.to_string())
}

/// What a group of committed items of one kind is called in a notification without task text.
fn kind_phrase(kind: CommittedKind, n: usize) -> String {
    let plural = n != 1;
    let noun = match kind {
        CommittedKind::Todo if plural => "new tasks",
        CommittedKind::Todo => "new task",
        CommittedKind::Finding if plural => "findings",
        CommittedKind::Finding => "finding",
        CommittedKind::Complete => "done",
        CommittedKind::Update => "updated",
        CommittedKind::Annotate if plural => "notes added",
        CommittedKind::Annotate => "note added",
        CommittedKind::Start => "started",
        CommittedKind::Stop => "stopped",
        CommittedKind::Snooze => "snoozed",
        CommittedKind::Delete => "deleted",
    };
    format!("{n} {noun}")
}

/// Committed items by kind, with their task numbers: `2 new tasks (#42, #43) · 1 done (#7)`.
fn describe_without_text(items: &[CommittedItem]) -> String {
    let mut groups: Vec<(CommittedKind, Vec<u64>, usize)> = Vec::new();
    for item in items {
        match groups.iter_mut().find(|(kind, _, _)| *kind == item.kind) {
            Some((_, ids, n)) => {
                *n += 1;
                ids.extend(item.id);
            }
            None => groups.push((item.kind, item.id.into_iter().collect(), 1)),
        }
    }
    groups
        .into_iter()
        .map(|(kind, ids, n)| {
            let mut phrase = kind_phrase(kind, n);
            if kind != CommittedKind::Finding && !ids.is_empty() {
                let shown: Vec<String> = ids
                    .iter()
                    .take(MAX_NOTIFIED_ITEMS)
                    .map(|id| format!("#{id}"))
                    .collect();
                let more = if ids.len() > MAX_NOTIFIED_ITEMS { ", …" } else { "" };
                phrase.push_str(&format!(" ({}{more})", shown.join(", ")));
            }
            phrase
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Title and one-line body summarizing a batch of committed items. Without `task_text` (the
/// default, `behavior.notify_task_text`), the body counts the items by kind with their task
/// numbers; with it, it lists the first `MAX_NOTIFIED_ITEMS` with a kind marker, task number and
/// description, then a count of the rest.
pub fn summarize_committed_items(
    items: &[CommittedItem],
    project: Option<&str>,
    task_text: bool,
) -> (String, String) {
    let title = match project {
        Some(p) => format!("taskvoice · saved {} ({p})", items.len()),
        None => format!("taskvoice · saved {}", items.len()),
    };
    if !task_text {
        return (title, describe_without_text(items));
    }
    let lines: Vec<String> = items
        .iter()
        .take(MAX_NOTIFIED_ITEMS)
        .map(|item| format!("{} {}", item_marker(item), item.description))
        .collect();
    let mut body = lines.join(" | ");
    if items.len() > MAX_NOTIFIED_ITEMS {
        body.push_str(&format!(" (+{} more)", items.len() - MAX_NOTIFIED_ITEMS));
    }
    (title, body)
}

/// Title and one-line body for a capture whose commit failed: what was saved (as in
/// [`summarize_committed_items`]), what was not and whether `taskvoice retry` has it, then why.
///
/// Taskwarrior's reason can name the task it refused to change, so it is shown only with
/// `task_text`, and even then `transcript` (the words the capture came from) is cut out of it: a
/// hook can echo a `transcript:` annotation. Without it the body says Taskwarrior refused the
/// change and where to see why.
pub fn summarize_commit_failure(
    failure: &CaptureCommitFailure,
    project: Option<&str>,
    transcript: Option<&str>,
    task_text: bool,
) -> (String, String) {
    let saved = failure.committed_items();
    let unsaved = failure.not_committed.len();
    let total = saved.len() + unsaved + usize::from(failure.uncertain_write.is_some());
    let scope = project.map(|p| format!(" ({p})")).unwrap_or_default();
    let title = if saved.is_empty() {
        format!("taskvoice · nothing saved{scope}")
    } else {
        format!("taskvoice · saved {} of {total}{scope}", saved.len())
    };
    let mut parts = Vec::new();
    if !saved.is_empty() {
        parts.push(summarize_committed_items(saved, project, task_text).1);
    }
    if failure.uncertain_write.is_some() {
        parts.push("1 write may have happened: check Taskwarrior before repeating it".to_string());
    }
    if unsaved > 0 {
        let rest = if failure.saved_path().is_some() {
            "kept for `taskvoice retry`"
        } else {
            "could NOT be kept for retry"
        };
        parts.push(format!("not saved: {unsaved} item(s), {rest}"));
    }
    if task_text {
        let reason = transcript.map_or_else(
            || failure.reason.trim().to_string(),
            |words| without_words(failure.reason.trim(), words),
        );
        if !reason.is_empty() {
            parts.push(reason);
        }
    } else {
        parts.push("Taskwarrior refused a change; `taskvoice retry` shows why".to_string());
    }
    (title, parts.join(" · "))
}

/// The notification note for committed changes Taskwarrior saved with a warning: the first
/// warning (without `transcript`) with `task_text`, else only how many there were, since the
/// warning quotes Taskwarrior or a hook, which can name a task.
pub fn saved_with_warning_note(warnings: &[&str], transcript: &str, task_text: bool) -> Option<String> {
    let first = warnings.first()?;
    let n = warnings.len();
    Some(if task_text {
        let more = match n {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        format!("{}{more}", without_words(first, transcript))
    } else if n == 1 {
        "Taskwarrior saved 1 change but reported an error".to_string()
    } else {
        format!("Taskwarrior saved {n} changes but reported an error")
    })
}

/// The body of the notification `--overlay` sends when a command fails: the error's first line,
/// unless the error comes from Taskwarrior (a refused or uncertain write, a failed read), whose
/// message can quote a task or a hook. Its full text stays in the overlay itself.
pub fn error_notification_body(err: &anyhow::Error) -> String {
    let from_taskwarrior = err.chain().any(|cause| {
        cause.is::<crate::taskwarrior::TaskwarriorError>() || cause.is::<CaptureCommitFailure>()
    });
    if from_taskwarrior {
        "Taskwarrior refused or could not confirm a change; the terminal shows why".to_string()
    } else {
        crate::ui::sanitize_display_text(&err.to_string())
    }
}

/// `text` with every copy of `words` (as given, or with its whitespace collapsed the way a
/// `transcript:` annotation stores it) replaced by `[your words]`.
pub(crate) fn without_words(text: &str, words: &str) -> String {
    let given = words.trim();
    let collapsed = given.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = text.to_string();
    for form in [given, collapsed.as_str()] {
        if !form.is_empty() {
            out = out.replace(form, "[your words]");
        }
    }
    out
}

fn truncate_notification_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let prefix: String = cleaned.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}

fn escape_pango_markup(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_formats_todos_findings_and_mutations() {
        let items = vec![
            CommittedItem {
                kind: CommittedKind::Todo,
                id: Some(42),
                uuid: None,
                description: "Benchmark RoPE".into(),
                project: Some("paper".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
                annotation: None,
                warning: None,
                prior_state: None,
                undo: None,
            },
            CommittedItem {
                kind: CommittedKind::Finding,
                id: None,
                uuid: None,
                description: "lr=1e-2 diverged".into(),
                project: Some("paper".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec!["finding".into()],
                annotation: None,
                warning: None,
                prior_state: None,
                undo: None,
            },
            CommittedItem {
                kind: CommittedKind::Complete,
                id: Some(7),
                uuid: None,
                description: "Send camera-ready".into(),
                project: Some("paper".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
                annotation: None,
                warning: None,
                prior_state: None,
                undo: None,
            },
        ];

        let (title, body) = summarize_committed_items(&items, Some("paper"), true);
        assert_eq!(title, "taskvoice · saved 3 (paper)");
        assert_eq!(
            body,
            "#42 Benchmark RoPE | ◆ lr=1e-2 diverged | ✓#7 Send camera-ready"
        );
        // By default no description reaches the notification (CQ-11).
        let (title, body) = summarize_committed_items(&items, Some("paper"), false);
        assert_eq!(title, "taskvoice · saved 3 (paper)");
        assert_eq!(body, "1 new task (#42) · 1 finding · 1 done (#7)");
    }

    #[test]
    fn notification_helpers_escape_markup_and_cap_length() {
        assert_eq!(
            escape_pango_markup("a < b & c > d"),
            "a &lt; b &amp; c &gt; d"
        );
        assert_eq!(
            escape_applescript("say \"hi\" \\ now"),
            "say \\\"hi\\\" \\\\ now"
        );
        let long = "x".repeat(400);
        let capped = truncate_notification_text(&long, 240);
        assert_eq!(capped.chars().count(), 240);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn an_overlay_error_from_taskwarrior_is_not_quoted_in_the_notification() {
        let err = anyhow::Error::new(crate::taskwarrior::TaskwarriorError::CommandFailed {
            code: Some(1),
            stderr: "Task 3 'Renew the lab license' is locked".into(),
        })
        .context("could not finish");
        let body = error_notification_body(&err);
        assert!(!body.contains("Renew the lab license"), "{body}");
        assert!(body.contains("Taskwarrior"), "{body}");
        let other = anyhow::anyhow!("no audio input device (microphone) found");
        assert_eq!(
            error_notification_body(&other),
            "no audio input device (microphone) found"
        );
    }
}
