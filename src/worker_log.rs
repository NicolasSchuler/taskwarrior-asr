//! Private event log of the hotkey capture worker: `worker.log` in the state directory.
//!
//! The worker runs detached with its output on `/dev/null`, and desktop notifications may be
//! disabled or have no backend, so this log is the durable trace of what it did. One line per
//! event: `<RFC 3339 local time> [pid <pid>] <INFO|ERROR> <message>`.
//!
//! It must never contain transcript text, task descriptions, instructions or API keys. Callers
//! log stages, counts, paths and error messages only, and every line is additionally scrubbed of
//! the values registered with [`WorkerLog::redact`] in case an error message echoes one.
//! Taskwarrior's own messages are never logged: they can name an existing task, and hooks can
//! print anything. `TaskwarriorError::log_summary` and `error_fact` keep only what failed and
//! how (exit code, signal, timeout, path).
//!
//! The file is created `0600` and kept bounded: once it would grow past [`MAX_LOG_BYTES`], only
//! its newest half is kept.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{Local, SecondsFormat};

use crate::domain::InputError;
use crate::state::{
    Durability, FileAccess, acquire_blocking_lock, open_private_append, write_file_atomic_with,
};
use crate::taskwarrior::TaskwarriorError;

/// Size above which the log is cut down to its newest half.
pub const MAX_LOG_BYTES: u64 = 256 * 1024;

const REDACTED: &str = "[redacted]";
const ERROR_LEVEL: &str = "ERROR";
const INFO_LEVEL: &str = "INFO";

/// Location of the worker log in `state_dir`.
pub fn worker_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("worker.log")
}

/// Appends events of one worker process to the worker log. Logging never fails the worker:
/// a log that cannot be written is skipped.
pub struct WorkerLog {
    path: PathBuf,
    pid: u32,
    /// Text that must never reach the log (transcript, descriptions, instructions, API keys).
    redactions: Vec<String>,
}

impl WorkerLog {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: worker_log_path(state_dir),
            pid: std::process::id(),
            redactions: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Never write `secret` to the log, even when an error message quotes it. Values shorter
    /// than four characters are ignored: replacing them would mangle ordinary words.
    pub fn redact(&mut self, secret: &str) {
        let mut push_variant = |candidate: String| {
            if candidate.chars().count() < 4 || self.redactions.iter().any(|r| r == &candidate) {
                return;
            }
            self.redactions.push(candidate);
        };
        let trimmed = secret.trim();
        push_variant(trimmed.to_string());
        // Also register the whitespace-collapsed form (matching `format_transcript_annotation`)
        // so errors quoting a collapsed transcript or multi-line instruction are still scrubbed.
        let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        push_variant(collapsed);
        // Longest first, so a value containing another is replaced whole.
        self.redactions.sort_by_key(|r| std::cmp::Reverse(r.len()));
    }

    pub fn info(&self, message: &str) {
        self.write(INFO_LEVEL, message);
    }

    pub fn error(&self, message: &str) {
        self.write(ERROR_LEVEL, message);
    }

    fn write(&self, level: &str, message: &str) {
        let line = format!(
            "{} [pid {}] {level} {}\n",
            Local::now().to_rfc3339_opts(SecondsFormat::Millis, false),
            self.pid,
            self.scrub(message)
        );
        let _ = append_bounded(&self.path, line.as_bytes(), MAX_LOG_BYTES);
    }

    /// One line of text with every registered secret replaced.
    fn scrub(&self, message: &str) -> String {
        let mut text: String = message
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        for secret in &self.redactions {
            let one_line: String = secret
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            text = text.replace(&one_line, REDACTED);
        }
        text
    }
}

/// Append `line` to the private file at `path`, first keeping only the newest half of the file
/// when the line would take it past `max_bytes`. Serialized across concurrent workers with a
/// sidecar lock so rotation cannot drop concurrent entries.
fn append_bounded(path: &Path, line: &[u8], max_bytes: u64) -> io::Result<()> {
    let lock_path = path.with_extension("lock");
    let _lock = acquire_blocking_lock(&lock_path)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to write worker log through symlink",
            ));
        }
        if meta.len() + line.len() as u64 > max_bytes {
            let data = fs::read(path)?;
            let cut = data.len().saturating_sub((max_bytes / 2) as usize);
            // Start the kept part at a line boundary.
            let start = data[cut..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |p| cut + p + 1);
            // A power cut may undo the rotation, keeping the longer log: diagnostics only.
            write_file_atomic_with(path, &data[start..], FileAccess::Private, Durability::Crash)?;
        }
    }
    let mut file = open_private_append(path)?;
    file.write_all(line)
}

/// [`TaskwarriorError::log_summary`] (or [`InputError::log_summary`], for a value rejected
/// before Taskwarrior was called) for the first such error in `err`'s chain; other errors (file
/// system problems, refusals naming a path) are kept whole.
pub(crate) fn error_fact(err: &anyhow::Error) -> String {
    err.chain()
        .find_map(|cause| {
            cause
                .downcast_ref::<TaskwarriorError>()
                .map(TaskwarriorError::log_summary)
                .or_else(|| {
                    cause
                        .downcast_ref::<InputError>()
                        .map(InputError::log_summary)
                })
        })
        .unwrap_or_else(|| format!("{err:#}"))
}

/// The message of the last error the worker process `pid` logged, if any.
pub fn last_logged_error(state_dir: &Path, pid: u32) -> Option<String> {
    let raw = fs::read_to_string(worker_log_path(state_dir)).ok()?;
    let marker = format!(" [pid {pid}] {ERROR_LEVEL} ");
    raw.lines().rev().find_map(|line| {
        line.split_once(&marker)
            .map(|(_, message)| message.to_string())
    })
}

/// An error line of the worker log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedError {
    /// RFC 3339 local time of the line.
    pub timestamp: String,
    pub message: String,
}

/// The last error logged by the most recent worker process in the log (the one that wrote the
/// last line), or `None` when it logged none or there is no log. Errors of earlier runs are left
/// out: a later run that logged none got past them.
pub fn last_run_error(state_dir: &Path) -> Option<LoggedError> {
    let raw = fs::read_to_string(worker_log_path(state_dir)).ok()?;
    let lines = raw.lines().rev().filter_map(parse_log_line);
    let (_, last_pid, _, _) = lines.clone().next()?;
    lines
        .take_while(|(_, pid, _, _)| *pid == last_pid)
        .find(|(_, _, level, _)| *level == ERROR_LEVEL)
        .map(|(timestamp, _, _, message)| LoggedError {
            timestamp: timestamp.to_string(),
            message: message.to_string(),
        })
}

/// A worker log line split into `(timestamp, pid, level, message)`.
fn parse_log_line(line: &str) -> Option<(&str, &str, &str, &str)> {
    let (timestamp, rest) = line.split_once(" [pid ")?;
    let (pid, rest) = rest.split_once("] ")?;
    let (level, message) = rest.split_once(' ').unwrap_or((rest, ""));
    Some((timestamp, pid, level, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A rejected value can be task text, so neither the Taskwarrior error that carries it nor
    /// the bare value error from planning reaches the log with it.
    #[test]
    fn error_fact_leaves_out_rejected_values() {
        let secret = "Email the reviewers about the private draft";
        let bare = anyhow::Error::new(InputError::InvalidDue { raw: secret.into() })
            .context("syncing the brief");
        let wrapped = anyhow::Error::new(TaskwarriorError::from(InputError::InvalidFilter {
            field: "tag",
            raw: secret.into(),
        }));
        assert_eq!(error_fact(&bare), "invalid due/wait date");
        assert_eq!(error_fact(&wrapped), "invalid filter `tag` value");
        assert!(
            format!("{bare:#}").contains(secret),
            "the message itself is unchanged"
        );
    }

    #[test]
    fn last_run_error_reports_only_the_most_recent_worker_process() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(last_run_error(tmp.path()), None, "no log yet");

        let path = worker_log_path(tmp.path());
        fs::write(
            &path,
            "2026-12-01T10:00:00.000+01:00 [pid 11] INFO worker started\n\
             2026-12-01T10:00:05.000+01:00 [pid 11] ERROR LLM unavailable (HTTP 401)\n\
             2026-12-02T09:00:00.000+01:00 [pid 12] INFO worker started\n\
             2026-12-02T09:00:04.000+01:00 [pid 12] INFO committed 2 item(s)\n",
        )
        .unwrap();
        assert_eq!(
            last_run_error(tmp.path()),
            None,
            "an earlier run's error is not reported once a later run succeeded"
        );

        let mut log = fs::read_to_string(&path).unwrap();
        log.push_str(
            "2026-12-03T08:00:00.000+01:00 [pid 13] INFO worker started\n\
             2026-12-03T08:00:02.000+01:00 [pid 13] ERROR taskwarrior binary `task` not found\n\
             2026-12-03T08:00:02.500+01:00 [pid 13] INFO capture saved for `taskvoice retry`\n",
        );
        fs::write(&path, log).unwrap();
        assert_eq!(
            last_run_error(tmp.path()),
            Some(LoggedError {
                timestamp: "2026-12-03T08:00:02.000+01:00".into(),
                message: "taskwarrior binary `task` not found".into(),
            })
        );
    }

    #[test]
    fn lines_are_timestamped_tagged_and_scrubbed_of_registered_secrets() {
        let tmp = TempDir::new().unwrap();
        let mut log = WorkerLog::new(tmp.path());
        log.redact("email the reviewers about the camera-ready");
        log.redact("sk-test-secret-key");
        log.redact("pap");
        log.info("worker started (cwd: /tmp/repo, project: paper)");
        log.error(
            "LLM unavailable (HTTP 401 for key sk-test-secret-key): echoed \"email the reviewers about the camera-ready\"\nsecond line",
        );

        let raw = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2, "{raw}");
        let pid = std::process::id();
        assert!(lines[0].contains(&format!(" [pid {pid}] INFO worker started")));
        assert!(
            chrono::DateTime::parse_from_rfc3339(lines[0].split(' ').next().unwrap()).is_ok(),
            "{}",
            lines[0]
        );
        assert!(!raw.contains("camera-ready"), "{raw}");
        assert!(!raw.contains("sk-test-secret-key"), "{raw}");
        assert!(lines[1].contains("[redacted]"));
        assert!(
            lines[1].ends_with("second line"),
            "one event per line: {raw}"
        );
        // Too short to redact safely: ordinary text stays readable.
        assert!(raw.contains("project: paper"), "{raw}");

        assert_eq!(
            last_logged_error(tmp.path(), pid).as_deref(),
            Some(
                "LLM unavailable (HTTP 401 for key [redacted]): echoed \"[redacted]\" second line"
            )
        );
        assert_eq!(last_logged_error(tmp.path(), pid + 1), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_private_even_when_it_already_existed() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let log = WorkerLog::new(tmp.path());
        log.info("first");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(log.path()), 0o600);

        fs::set_permissions(log.path(), fs::Permissions::from_mode(0o644)).unwrap();
        log.info("second");
        assert_eq!(mode(log.path()), 0o600);
    }

    #[test]
    fn the_log_keeps_its_newest_lines_within_the_cap() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("bounded.log");
        let max = 1_000;
        for i in 0..200 {
            append_bounded(&path, format!("event {i:04}\n").as_bytes(), max).unwrap();
        }
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.len() as u64 <= max, "{} bytes", raw.len());
        assert!(raw.ends_with("event 0199\n"));
        assert!(!raw.contains("event 0000"));
        // Cut at a line boundary: every kept line is whole.
        assert!(raw.lines().all(|l| l.len() == 10), "{raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
