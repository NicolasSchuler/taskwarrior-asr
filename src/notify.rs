use std::process::{Command, Stdio};

use uuid::Uuid;

use crate::kitty;
use crate::taskwarrior::{CommittedItem, ItemKind};

const MAX_NOTIFICATION_BODY_CHARS: usize = 240;

/// Send a desktop notification with automatic Kitty OSC 99 preference (outside tmux) and OS
/// fallback. Fails silently in headless environments where no notification backend is available.
pub fn send_notification(enabled: bool, title: &str, body: &str) {
    if !enabled {
        return;
    }

    let safe_title = truncate_notification_text(title, 120);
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

/// Format a rich, compact notification summary for a batch of committed Taskwarrior items.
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
        .take(4)
        .map(|item| {
            let prefix = match item.kind {
                ItemKind::Todo => item
                    .id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "+todo".to_string()),
                ItemKind::Finding => "◆".to_string(),
                ItemKind::Complete => item
                    .id
                    .map(|id| format!("✓#{id}"))
                    .unwrap_or_else(|| "✓".to_string()),
                ItemKind::Update => item
                    .id
                    .map(|id| format!("✎#{id}"))
                    .unwrap_or_else(|| "✎".to_string()),
                ItemKind::Annotate => item
                    .id
                    .map(|id| format!("📝#{id}"))
                    .unwrap_or_else(|| "📝".to_string()),
                ItemKind::Start => item
                    .id
                    .map(|id| format!("▶#{id}"))
                    .unwrap_or_else(|| "▶".to_string()),
                ItemKind::Stop => item
                    .id
                    .map(|id| format!("■#{id}"))
                    .unwrap_or_else(|| "■".to_string()),
            };
            format!("{prefix} {}", item.description)
        })
        .collect();

    let mut body = lines.join(" | ");
    if items.len() > 4 {
        body.push_str(&format!(" (+{} more)", items.len() - 4));
    }
    (title, body)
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

#[cfg(any(target_os = "macos", test))]
fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}

#[cfg(any(target_os = "linux", test))]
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
                kind: ItemKind::Todo,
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
            },
            CommittedItem {
                kind: ItemKind::Finding,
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
            },
            CommittedItem {
                kind: ItemKind::Complete,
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
