//! Desktop notifications: Kitty OSC 99 when running in Kitty outside tmux, otherwise
//! `osascript` on macOS or `notify-send` on Linux (nothing on other systems).
//!
//! Notifications are best effort: a missing backend or a failing notifier is ignored, and the
//! notifier process is never waited for on the caller's thread. Title and body are flattened to
//! one line and truncated before they reach any backend, and escaped for AppleScript or Pango
//! markup as the backend requires.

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

/// Send a desktop notification, preferring Kitty OSC 99 (outside tmux) and falling back to the
/// OS notifier. Does nothing when `enabled` is false or no notification backend is available.
pub fn send_notification(enabled: bool, title: &str, body: &str) {
    if !enabled {
        return;
    }

    let safe_title = truncate_notification_text(title, MAX_NOTIFICATION_TITLE_CHARS);
    let safe_body = truncate_notification_text(body, MAX_NOTIFICATION_BODY_CHARS);

    let id = format!("tv-{}", &Uuid::new_v4().simple().to_string()[..8]);
    if kitty::send_osc99_notification(&id, &safe_title, &safe_body) {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let escaped_title = escape_applescript(&safe_title);
        let escaped_body = escape_applescript(&safe_body);
        let script =
            format!("display notification \"{escaped_body}\" with title \"{escaped_title}\"");
        if let Ok(mut child) = Command::new("osascript")
            .args(["-e", &script])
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

    #[cfg(target_os = "linux")]
    {
        let escaped_body = escape_pango_markup(&safe_body);
        if let Ok(mut child) = Command::new("notify-send")
            .args(["--app-name=taskvoice", "--", &safe_title, &escaped_body])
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
}

/// The notifier that took a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notifier {
    /// Kitty's own notifications (OSC 99).
    Kitty,
    /// `osascript`, which macOS lists as Script Editor in its notification settings.
    Osascript,
    /// `notify-send`.
    NotifySend,
}

/// Send one notification the way captures do and wait for the notifier's answer, for
/// `doctor --notify`. `Err` says why none could be sent. Whether it was shown cannot be known:
/// the system may still hide it.
pub fn send_test_notification(title: &str, body: &str) -> Result<Notifier, String> {
    let id = format!("tv-{}", &Uuid::new_v4().simple().to_string()[..8]);
    if kitty::send_osc99_notification(&id, title, body) {
        return Ok(Notifier::Kitty);
    }
    let (notifier, program, args): (Notifier, &str, Vec<String>) = if cfg!(target_os = "macos") {
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            escape_applescript(body),
            escape_applescript(title)
        );
        (Notifier::Osascript, "osascript", vec!["-e".into(), script])
    } else if cfg!(target_os = "linux") {
        (
            Notifier::NotifySend,
            "notify-send",
            vec![
                "--app-name=taskvoice".into(),
                "--".into(),
                title.into(),
                escape_pango_markup(body),
            ],
        )
    } else {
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

/// Title and one-line body summarizing a batch of committed items: the first
/// `MAX_NOTIFIED_ITEMS` with a kind marker and task ID, then a count of the rest.
pub fn summarize_committed_items(
    items: &[CommittedItem],
    project: Option<&str>,
) -> (String, String) {
    let title = match project {
        Some(p) => format!("taskvoice · saved {} ({p})", items.len()),
        None => format!("taskvoice · saved {}", items.len()),
    };

    let lines: Vec<String> = items
        .iter()
        .take(MAX_NOTIFIED_ITEMS)
        .map(|item| {
            let prefix = match item.kind {
                CommittedKind::Todo => item
                    .id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "+todo".to_string()),
                CommittedKind::Finding => "◆".to_string(),
                CommittedKind::Complete => item
                    .id
                    .map(|id| format!("✓#{id}"))
                    .unwrap_or_else(|| "✓".to_string()),
                CommittedKind::Update => item
                    .id
                    .map(|id| format!("✎#{id}"))
                    .unwrap_or_else(|| "✎".to_string()),
                CommittedKind::Annotate => item
                    .id
                    .map(|id| format!("📝#{id}"))
                    .unwrap_or_else(|| "📝".to_string()),
                CommittedKind::Start => item
                    .id
                    .map(|id| format!("▶#{id}"))
                    .unwrap_or_else(|| "▶".to_string()),
                CommittedKind::Stop => item
                    .id
                    .map(|id| format!("■#{id}"))
                    .unwrap_or_else(|| "■".to_string()),
                CommittedKind::Snooze => item
                    .id
                    .map(|id| format!("⏸#{id}"))
                    .unwrap_or_else(|| "⏸".to_string()),
                CommittedKind::Delete => item
                    .id
                    .map(|id| format!("✗#{id}"))
                    .unwrap_or_else(|| "✗".to_string()),
            };
            format!("{prefix} {}", item.description)
        })
        .collect();

    let mut body = lines.join(" | ");
    if items.len() > MAX_NOTIFIED_ITEMS {
        body.push_str(&format!(" (+{} more)", items.len() - MAX_NOTIFIED_ITEMS));
    }
    (title, body)
}

/// Title and one-line body for a capture whose commit failed: what was saved (as in
/// [`summarize_committed_items`]), what was not and whether `taskvoice retry` has it, then
/// Taskwarrior's reason (last, so truncation never hides where the rest went).
///
/// Taskwarrior's reason is shown because it says what went wrong, and may name the task it
/// refused to change. `transcript` (the words the capture came from) is cut out of it: a hook
/// can echo a `transcript:` annotation, and notifications never show raw transcripts.
pub fn summarize_commit_failure(
    failure: &CaptureCommitFailure,
    project: Option<&str>,
    transcript: Option<&str>,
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
        parts.push(summarize_committed_items(saved, project).1);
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
    let reason = transcript.map_or_else(
        || failure.reason.trim().to_string(),
        |words| without_words(failure.reason.trim(), words),
    );
    if !reason.is_empty() {
        parts.push(reason);
    }
    (title, parts.join(" · "))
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

        let (title, body) = summarize_committed_items(&items, Some("paper"));
        assert_eq!(title, "taskvoice · saved 3 (paper)");
        assert_eq!(
            body,
            "#42 Benchmark RoPE | ◆ lr=1e-2 diverged | ✓#7 Send camera-ready"
        );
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
}
