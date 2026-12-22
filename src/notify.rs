//! What taskvoice reports outside the terminal: desktop notifications, and the user's own event
//! command (`behavior.on_event`).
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
//!
//! An [`Event`] runs the command in `behavior.on_event` (argv, no shell) with the event's kind,
//! project, count and source in `TASKVOICE_*` variables and nothing else, detached and never
//! waited for, so a slow or failing command cannot hold up or break a capture.

use std::process::{Command, Stdio};

use uuid::Uuid;

use crate::capture_commit::CaptureCommitFailure;
use crate::domain::CommittedKind;
use crate::history::CommittedItem;
use crate::kitty;
use crate::process::without_taskvoice_variables;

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
    spawn_and_forget(without_taskvoice_variables(&mut Command::new(program)).args(&args));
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
    let title = truncate_notification_text(title, 100);
    let body = truncate_notification_text(body, 200);
    if Notifier::try_kitty(&title, &body) {
        return Ok(Notifier::Kitty);
    }
    let Some(notifier) = Notifier::system() else {
        return Err("this system has no notifier taskvoice can use".into());
    };
    let Some((program, args)) = notifier.command(&title, &body) else {
        return Err("this system has no notifier taskvoice can use".into());
    };
    match without_taskvoice_variables(&mut Command::new(program))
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

/// What happened, for the user's `behavior.on_event` command (`TASKVOICE_EVENT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// The microphone opened for a capture.
    RecordingStarted,
    /// The recording ended (the capture is now transcribed and structured).
    RecordingStopped,
    /// Changes were written to Taskwarrior (`TASKVOICE_COUNT` of them).
    Committed,
    /// A capture ended without writing everything it meant to.
    Failed,
    /// A capture waits in the inbox for Review (`TASKVOICE_COUNT` proposals, 0 when its words
    /// are not structured yet).
    Queued,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecordingStarted => "recording_started",
            Self::RecordingStopped => "recording_stopped",
            Self::Committed => "committed",
            Self::Failed => "failed",
            Self::Queued => "queued",
        }
    }
}

/// One event for the `behavior.on_event` command. Only these fields reach it: never task text,
/// transcripts, instructions or paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event<'a> {
    pub kind: EventKind,
    /// The capture's project (`TASKVOICE_PROJECT`, empty when it has none).
    pub project: Option<&'a str>,
    /// How many changes were committed or queued (`TASKVOICE_COUNT`), when that is known.
    pub count: Option<usize>,
    /// What made the capture (`TASKVOICE_SOURCE`): `hotkey`, `voice`, `text`, `retry`, `inbox`,
    /// `import` or `agent`.
    pub source: &'a str,
}

impl<'a> Event<'a> {
    pub fn new(kind: EventKind, source: &'a str, project: Option<&'a str>) -> Self {
        Self {
            kind,
            project,
            count: None,
            source,
        }
    }

    pub fn with_count(self, count: usize) -> Self {
        Self {
            count: Some(count),
            ..self
        }
    }

    /// The variables the command gets, in addition to the environment taskvoice runs in.
    fn variables(&self) -> [(&'static str, String); 4] {
        [
            ("TASKVOICE_EVENT", self.kind.as_str().to_string()),
            (
                "TASKVOICE_PROJECT",
                self.project.unwrap_or_default().to_string(),
            ),
            (
                "TASKVOICE_COUNT",
                self.count.map(|n| n.to_string()).unwrap_or_default(),
            ),
            ("TASKVOICE_SOURCE", self.source.to_string()),
        ]
    }
}

/// Run the user's `behavior.on_event` command (`argv`, from their own config file only) for
/// `event`: without a shell, in a session of its own so a closing terminal does not end it, with
/// no input or output, and never waited for. Nothing happens when `argv` is empty; a command
/// that cannot start is ignored.
pub fn emit_event(argv: &[String], event: &Event<'_>) {
    if let Some(mut cmd) = event_command(argv, event, std::env::vars_os()) {
        crate::process::detach_from_terminal(&mut cmd);
        spawn_and_forget(&mut cmd);
    }
}

/// The command for `event`: `argv` with the `inherited` environment minus every `TASKVOICE_*`
/// variable (the hotkey worker's carry the capture's instructions, and keys can be set that
/// way), plus the event's own variables. `None` when `argv` names no program.
fn event_command(
    argv: &[String],
    event: &Event<'_>,
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Option<Command> {
    let (program, args) = argv.split_first()?;
    if program.trim().is_empty() {
        return None;
    }
    let mut cmd = Command::new(program);
    cmd.args(args).env_clear();
    cmd.envs(
        inherited
            .into_iter()
            .filter(|(name, _)| !crate::process::is_taskvoice_variable(name)),
    );
    cmd.envs(event.variables());
    Some(cmd)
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
                let more = if ids.len() > MAX_NOTIFIED_ITEMS {
                    ", …"
                } else {
                    ""
                };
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
        parts.push(format!(
            "not saved: {}, {rest}",
            crate::text::count_noun(unsaved, "item", "items")
        ));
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
pub fn saved_with_warning_note(
    warnings: &[&str],
    transcript: &str,
    task_text: bool,
) -> Option<String> {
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

/// What a failure notification says instead of an error nothing vouches for.
const COMMAND_FAILED: &str = "The command failed; the terminal shows why";

/// The body of the notification `--overlay` sends when a command fails. It fails closed: it
/// describes only the first error in the chain whose type [`describe_error`] lists, never the
/// context wrapped around it, and any other error gets one fixed sentence. Untyped errors and
/// most others can quote a task, the user's query, a tag or a hook's output; the full message
/// stays in the terminal.
pub fn error_notification_body(err: &anyhow::Error) -> String {
    // Control characters are blanked when the notification is sent; escape sequences go here.
    err.chain().find_map(describe_error).map_or_else(
        || COMMAND_FAILED.to_string(),
        |text| crate::text::strip_ansi(&text),
    )
}

/// What a notification may say about `cause`, for the error types checked to carry nothing
/// private; `None` for every other type. Each type is matched variant by variant with no
/// catch-all, so a new variant must be checked too: a server address (already reduced to its
/// origin), status, model, program name or config path may appear, but never a provider's body,
/// a library's message, task text, a transcript or anything the user typed. Add an error type
/// only on purpose, after checking each of its variants the same way: an error type that is not
/// listed here is never quoted.
fn describe_error(cause: &(dyn std::error::Error + 'static)) -> Option<String> {
    use crate::asr::AsrError;
    use crate::audio::AudioError;
    use crate::config::ConfigError;
    use crate::llm::LlmError;

    if let Some(err) = cause.downcast_ref::<AsrError>() {
        return Some(match err {
            AsrError::Unauthorized { .. } => {
                "the ASR server refused the API key (HTTP 401/403)".to_string()
            }
            AsrError::NotFound { url, model } => {
                format!("ASR endpoint or model `{model}` not found at `{url}`")
            }
            AsrError::Timeout {
                url, timeout_secs, ..
            } => format!("ASR request timed out after {timeout_secs}s against `{url}`"),
            AsrError::ConnectionFailed { url, .. } => {
                format!("could not connect to ASR server at `{url}`")
            }
            AsrError::HttpStatus { status, url, .. } => {
                format!("ASR server returned HTTP {status} from `{url}`")
            }
            AsrError::EmptyTranscript => "ASR returned an empty transcript".to_string(),
            AsrError::InvalidResponse(_) => {
                "the ASR server's reply was not a transcript".to_string()
            }
            AsrError::Command { program, .. } => {
                format!("speech-to-text command `{program}` failed")
            }
        });
    }
    if let Some(err) = cause.downcast_ref::<LlmError>() {
        return Some(match err {
            LlmError::Unauthorized { .. } => {
                "the LLM server refused the API key (HTTP 401/403)".to_string()
            }
            LlmError::NotFound { url, model } => {
                format!("LLM endpoint or model `{model}` not found at `{url}`")
            }
            LlmError::Timeout { url, timeout_secs } => {
                format!("LLM request timed out after {timeout_secs}s against `{url}`")
            }
            LlmError::ConnectionFailed { url, .. } => {
                format!("could not connect to LLM server at `{url}`")
            }
            LlmError::HttpStatus { status, url, .. } => {
                format!("LLM server returned HTTP {status} from `{url}`")
            }
            LlmError::Interrupted { url } => {
                format!("the LLM server at `{url}` stopped before the answer was complete")
            }
            LlmError::InvalidSchema(_) => "the LLM's answer could not be used".to_string(),
        });
    }
    if let Some(err) = cause.downcast_ref::<AudioError>() {
        return Some(
            match err {
                AudioError::NoInputDevice => "no audio input device (microphone) found",
                AudioError::DeviceNotFound { .. } => {
                    "the configured audio input device was not found"
                }
                AudioError::ConfigError(_) => "failed to query the microphone configuration",
                AudioError::StreamError(_) => "failed to open the audio input stream",
                AudioError::EncodeError(_) => "failed to encode or decode WAV audio",
                AudioError::ReadFile { .. } => "failed to read the audio file",
                AudioError::TooLongToConvert { .. } => {
                    "the audio file is too long to convert for speech-to-text"
                }
                AudioError::LongerThanMeetingLimit { .. } => {
                    "the audio file is longer than `meeting.max_duration_secs` allows"
                }
                AudioError::EmptyCapture => "no audio samples were captured",
                AudioError::MicrophoneLost(_) => {
                    "the microphone stopped working before any audio was recorded"
                }
                AudioError::NoMicrophoneSupport => {
                    "this taskvoice was built without microphone support"
                }
                AudioError::SystemAudio(_) => {
                    "the computer's sound could not be recorded (`meeting --system-audio`)"
                }
            }
            .to_string(),
        );
    }
    if let Some(err) = cause.downcast_ref::<ConfigError>() {
        return Some(match err {
            ConfigError::NoHomeDir => "could not determine user home directory".to_string(),
            ConfigError::ReadFailed { path, .. } => {
                format!("failed to read config file {}", path.display())
            }
            ConfigError::ParseFailed { path, .. } => {
                format!("failed to parse config file {}", path.display())
            }
            ConfigError::WriteFailed { path, .. } => {
                format!("failed to write config file {}", path.display())
            }
            ConfigError::InvalidValue { key, path, .. } => {
                format!("invalid `{key}` in {}", path.display())
            }
        });
    }
    if cause.is::<crate::taskwarrior::TaskwarriorError>() || cause.is::<CaptureCommitFailure>() {
        return Some(
            "Taskwarrior refused or could not confirm a change; the terminal shows why".to_string(),
        );
    }
    None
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
    let stripped = crate::text::strip_ansi(raw);
    let cleaned: String = stripped
        .chars()
        .filter_map(|c| {
            if crate::text::is_bidi_control(c) {
                None
            } else if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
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
        // By default no description reaches the notification.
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
    }

    /// Fails closed: an untyped error (a weak match quoting the closest task, a refused tag) gets
    /// the fixed sentence, and a listed error is described without the context around it.
    #[test]
    fn an_overlay_error_of_an_unlisted_type_gets_one_fixed_sentence() {
        let weak = anyhow::anyhow!(
            "no open task contains every word of `zebrafish`; the closest is #3 \"Call Marta\""
        );
        assert_eq!(error_notification_body(&weak), COMMAND_FAILED);
        let input = anyhow::Error::new(crate::domain::InputError::InvalidFilter {
            field: "tag",
            raw: "Marta".into(),
        });
        assert_eq!(error_notification_body(&input), COMMAND_FAILED);
        let wrapped = anyhow::Error::new(crate::audio::AudioError::NoInputDevice)
            .context("while recording \"Call Marta\"");
        assert_eq!(
            error_notification_body(&wrapped),
            "no audio input device (microphone) found"
        );
    }

    /// Every variant of every listed type, with private text in each free-form field: only the
    /// server address, status, model, program and config path may come through.
    #[test]
    fn listed_errors_are_described_without_bodies_messages_or_the_users_words() {
        use crate::asr::AsrError;
        use crate::audio::AudioError;
        use crate::config::ConfigError;
        use crate::http::ConnectFailure;
        use crate::llm::LlmError;
        const PRIVATE: &str = "Call Marta about the grant";
        let url = || "http://asr.example:8081".to_string();
        let io = || std::io::Error::other(PRIVATE);
        let errors: Vec<anyhow::Error> = vec![
            AsrError::Unauthorized {
                hint: PRIVATE.into(),
            }
            .into(),
            AsrError::NotFound {
                url: url(),
                model: "whisper".into(),
            }
            .into(),
            AsrError::Timeout {
                url: url(),
                timeout_secs: 9,
                basis: PRIVATE.into(),
            }
            .into(),
            AsrError::ConnectionFailed {
                url: url(),
                failure: ConnectFailure::Other,
                details: PRIVATE.into(),
                attempts: 2,
            }
            .into(),
            AsrError::HttpStatus {
                status: 500,
                url: url(),
                body: PRIVATE.into(),
                attempts: 1,
            }
            .into(),
            AsrError::EmptyTranscript.into(),
            AsrError::InvalidResponse(PRIVATE.into()).into(),
            AsrError::Command {
                program: "whisper-cli".into(),
                problem: PRIVATE.into(),
            }
            .into(),
            LlmError::Unauthorized {
                hint: PRIVATE.into(),
            }
            .into(),
            LlmError::NotFound {
                url: url(),
                model: "qwen3".into(),
            }
            .into(),
            LlmError::Timeout {
                url: url(),
                timeout_secs: 9,
            }
            .into(),
            LlmError::ConnectionFailed {
                url: url(),
                failure: ConnectFailure::Other,
                details: PRIVATE.into(),
                attempts: 2,
            }
            .into(),
            LlmError::HttpStatus {
                status: 500,
                url: url(),
                body: PRIVATE.into(),
                attempts: 1,
            }
            .into(),
            LlmError::Interrupted { url: url() }.into(),
            LlmError::InvalidSchema(PRIVATE.into()).into(),
            AudioError::NoInputDevice.into(),
            AudioError::DeviceNotFound {
                name: PRIVATE.into(),
                available: PRIVATE.into(),
            }
            .into(),
            AudioError::ConfigError(PRIVATE.into()).into(),
            AudioError::StreamError(PRIVATE.into()).into(),
            AudioError::EncodeError(PRIVATE.into()).into(),
            AudioError::ReadFile {
                path: PRIVATE.into(),
                source: io(),
            }
            .into(),
            AudioError::EmptyCapture.into(),
            AudioError::TooLongToConvert {
                secs: 9_000,
                limit_secs: 7_200,
            }
            .into(),
            AudioError::MicrophoneLost(PRIVATE.into()).into(),
            AudioError::NoMicrophoneSupport.into(),
            AudioError::SystemAudio(PRIVATE.into()).into(),
            ConfigError::NoHomeDir.into(),
            ConfigError::ReadFailed {
                path: "/cfg/config.toml".into(),
                source: io(),
            }
            .into(),
            ConfigError::ParseFailed {
                path: "/cfg/config.toml".into(),
                message: PRIVATE.into(),
            }
            .into(),
            ConfigError::WriteFailed {
                path: "/cfg/config.toml".into(),
                source: io(),
            }
            .into(),
            ConfigError::InvalidValue {
                key: "behavior.default_due_time",
                value: PRIVATE.into(),
                path: "/cfg/config.toml".into(),
                expected: "HH:MM",
            }
            .into(),
        ];
        for err in &errors {
            let body = error_notification_body(err);
            assert_ne!(body, COMMAND_FAILED, "{err}");
            assert!(!body.contains("Marta"), "{err}: {body}");
        }
        let described: Vec<String> = errors.iter().map(error_notification_body).collect();
        assert!(
            described
                .iter()
                .any(|b| b.contains("http://asr.example:8081"))
        );
        assert!(described.iter().any(|b| b.contains("/cfg/config.toml")));
    }

    /// The event command gets the event, project, count and source, and is never waited for.
    #[cfg(unix)]
    #[test]
    fn the_event_command_gets_four_variables_and_runs_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env.txt");
        let go = dir.path().join("go");
        // The command waits (at most a minute) until the test lets it go, so a caller that
        // waited for it would never see it finish.
        let script = format!(
            "i=0; while [ ! -f '{go}' ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done; \
             env | grep '^TASKVOICE_' > '{out}.part' && mv '{out}.part' '{out}'",
            go = go.display(),
            out = out.display()
        );
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script];
        let event = Event::new(EventKind::Committed, "hotkey", Some("paper")).with_count(3);
        emit_event(&argv, &event);
        assert!(!out.exists(), "emit_event waited for the command");
        std::fs::write(&go, "").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !out.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let env = std::fs::read_to_string(&out).unwrap();
        let mut lines: Vec<&str> = env.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                "TASKVOICE_COUNT=3",
                "TASKVOICE_EVENT=committed",
                "TASKVOICE_PROJECT=paper",
                "TASKVOICE_SOURCE=hotkey",
            ]
        );
        // Nothing to run, or a program that does not exist: nothing happens.
        emit_event(&[], &event);
        emit_event(&["/nonexistent/taskvoice-hook".to_string()], &event);
    }

    /// The worker's environment carries the capture's instructions (and may carry keys): none of
    /// taskvoice's own variables reach the command, the rest of the environment does.
    #[test]
    fn the_event_command_never_inherits_taskvoice_variables() {
        let inherited = [
            ("PATH", "/usr/bin"),
            ("TASKVOICE_WORKER_INSTRUCTIONS", "Call Marta"),
            ("TASKVOICE_LLM_API_KEY", "sk-private"),
            ("TASKVOICE_EVENT", "forged"),
        ]
        .map(|(k, v)| (k.into(), v.into()));
        let event = Event::new(EventKind::Failed, "voice", None);
        let cmd = event_command(&["hook".to_string()], &event, inherited).unwrap();
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let value = |name: &str| {
            envs.iter()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(value("PATH").as_deref(), Some("/usr/bin"));
        assert_eq!(value("TASKVOICE_EVENT").as_deref(), Some("failed"));
        assert_eq!(value("TASKVOICE_PROJECT").as_deref(), Some(""));
        assert_eq!(value("TASKVOICE_COUNT").as_deref(), Some(""));
        assert_eq!(value("TASKVOICE_SOURCE").as_deref(), Some("voice"));
        assert_eq!(value("TASKVOICE_WORKER_INSTRUCTIONS"), None);
        assert_eq!(value("TASKVOICE_LLM_API_KEY"), None);
        assert!(event_command(&[" ".to_string()], &event, []).is_none());
    }
}
