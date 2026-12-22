//! Local performance telemetry: one [`PerfRecord`] per capture appended to `perf.jsonl` in the
//! state directory, the timing badge on receipts, `--timings`, and the `taskvoice perf` report.
//!
//! Records are written only when `behavior.record_metrics` is on, and recording never fails a
//! command: every I/O error is ignored. Records hold timings, counts, model names and the project
//! name; they must never hold transcript text, task descriptions or credentials. Writers
//! serialize on `perf.lock` (`flock`); readers take no lock and skip lines that do not parse.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(test)]
use chrono::Duration as ChronoDuration;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::shown_model;
use crate::state::format::{ReadError, from_json, to_json_line};
use crate::state::{
    Durability, FileAccess, acquire_blocking_lock, open_private_append, write_file_atomic_with,
};
pub(crate) mod presentation;

/// Maximum size of the log including the next record.
const MAX_PERF_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Newest records kept when `perf.jsonl` is trimmed.
const KEEP_ROTATED_LINES: usize = 5_000;
const BADGE_HISTORY: usize = 20;

/// Wall-clock time of each step of one invocation, in milliseconds; the `ms` object of a
/// [`PerfRecord`]. A step that did not run is `None` and omitted from the JSON; every field
/// defaults when absent, so records missing a field still load.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StageTimingsMs {
    /// Opening the microphone stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_open: Option<u64>,
    /// From starting the stream to the first audio samples arriving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_audio: Option<u64>,
    /// Resolving the repository context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// Resampling and WAV encoding after the recording stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode: Option<u64>,
    /// Transcription, including retries; for meetings the sum over all chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr: Option<u64>,
    /// Time spent waiting for the Taskwarrior snapshot, including preparing question context
    /// for `ask`. For concurrent reads this excludes time hidden by other stages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<u64>,
    /// LLM structuring, summary or answer, including repair attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<u64>,
    /// Committing the items to Taskwarrior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<u64>,
    /// Rewriting the `sync_markdown` mirror.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_md: Option<u64>,
}

impl StageTimingsMs {
    /// Sum of the steps after recording: encode, ASR, snapshot wait, LLM, commit and Markdown
    /// sync. Excludes microphone start-up, context resolution, speaking and Review time.
    pub fn total_machine_ms(&self) -> u64 {
        [
            self.encode,
            self.asr,
            self.snapshot,
            self.llm,
            self.commit,
            self.sync_md,
        ]
        .into_iter()
        .flatten()
        .fold(0, u64::saturating_add)
    }
}

/// One line of `perf.jsonl` in the state directory (JSON Lines, mode `0600`).
///
/// Compatibility: fields added after the first records carry `#[serde(default)]`, so older lines
/// still load; a line that fails to parse is skipped by [`load_perf_records`]. New fields must
/// default as well.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfRecord {
    /// When the record was written.
    pub ts: DateTime<Utc>,
    /// The flow that ran, e.g. `voice`, `toggle`, `retry`, `ask`, `meeting`, `meeting_reprocess`.
    pub cmd: String,
    /// How it ended, e.g. `ok`, `committed`, `silent`, `asr_error`, `commit_error`,
    /// `commit_partial_error`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Length of the recorded audio in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    /// Token counts as reported by the server's `usage`, when it reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    /// The LLM's first answer was unusable and a repair request produced the result.
    #[serde(default)]
    pub llm_repaired: bool,
    /// The LLM failed and fallback output was used instead of a structured result.
    #[serde(default)]
    pub llm_fallback: bool,
    /// Number of items committed.
    #[serde(default)]
    pub items: usize,
    /// Number of `task` processes started.
    #[serde(default)]
    pub task_calls: usize,
    pub ms: StageTimingsMs,
    /// [`StageTimingsMs::total_machine_ms`] at the time of writing.
    pub total_machine_ms: u64,
}

impl PerfRecord {
    /// ASR real-time factor (`asr_secs / audio_secs`); lower is faster (<1.0 = faster than realtime).
    pub fn asr_rtf(&self) -> Option<f64> {
        let asr_ms = self.ms.asr? as f64;
        let audio_s = self.audio_secs.filter(|&s| s > 0.05)?;
        Some((asr_ms / 1000.0) / audio_s)
    }

    /// LLM generation throughput in tokens/sec when the server returned `usage.completion_tokens`.
    pub fn llm_tok_per_sec(&self) -> Option<f64> {
        let llm_ms = self.ms.llm.filter(|&m| m > 0)? as f64;
        let toks = self.completion_tokens.filter(|&t| t > 0)? as f64;
        Some(toks / (llm_ms / 1000.0))
    }
}

/// Collects a [`PerfRecord`]'s fields while one invocation runs; [`RunMetrics::into_record`]
/// stamps the time and outcome.
#[derive(Debug, Clone)]
pub struct RunMetrics {
    pub cmd: String,
    pub project: Option<String>,
    pub audio_secs: Option<f64>,
    pub asr_model: Option<String>,
    pub llm_model: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub llm_repaired: bool,
    pub llm_fallback: bool,
    pub items: usize,
    pub task_calls: usize,
    pub ms: StageTimingsMs,
}

impl RunMetrics {
    pub fn new(cmd: impl Into<String>) -> Self {
        Self {
            cmd: cmd.into(),
            project: None,
            audio_secs: None,
            asr_model: None,
            llm_model: None,
            prompt_tokens: None,
            completion_tokens: None,
            llm_repaired: false,
            llm_fallback: false,
            items: 0,
            task_calls: 0,
            ms: StageTimingsMs::default(),
        }
    }

    pub fn into_record(self, outcome: impl Into<String>) -> PerfRecord {
        let total = self.ms.total_machine_ms();
        PerfRecord {
            ts: Utc::now(),
            cmd: self.cmd,
            outcome: outcome.into(),
            project: self.project,
            audio_secs: self.audio_secs,
            // A key pasted into a model setting is not kept.
            asr_model: self.asr_model.map(|model| shown_model(&model).to_string()),
            llm_model: self.llm_model.map(|model| shown_model(&model).to_string()),
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            llm_repaired: self.llm_repaired,
            llm_fallback: self.llm_fallback,
            items: self.items,
            task_calls: self.task_calls,
            ms: self.ms,
            total_machine_ms: total,
        }
    }
}

/// Format version of the `perf.jsonl` lines this build writes and reads (see
/// [`crate::state::format`]).
pub(crate) const PERF_FORMAT: u32 = 1;

/// `perf.jsonl` in the state directory.
pub fn perf_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("perf.jsonl")
}

/// Append a private record under `perf.lock`, making space before the file exceeds its limit.
/// Recording is best effort. A single oversized record must not displace the entire log.
pub fn record_perf(state_dir: &Path, enabled: bool, record: &PerfRecord) {
    if !enabled {
        return;
    }
    let Ok(line) = to_json_line(record, PERF_FORMAT) else {
        return;
    };
    let Some(available) = MAX_PERF_FILE_BYTES.checked_sub(line.len() + 1) else {
        return;
    };
    let Ok(_lock) = acquire_blocking_lock(&state_dir.join("perf.lock")) else {
        return;
    };
    let path = perf_log_path(state_dir);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return;
        }
        if meta.len() > available as u64 && rotate_perf_log(&path, available).is_err() {
            return;
        }
    }
    if let Ok(mut file) = open_private_append(&path) {
        let _ = writeln!(file, "{line}");
    }
}

fn rotate_perf_log(path: &Path, available: usize) -> std::io::Result<()> {
    let bytes = fs::read(path)?;
    // Leave a quarter of the log free so large records don't trigger a
    // rewrite on every append, even if fewer than 5,000 rows fit.
    let mut remaining = available.min(MAX_PERF_FILE_BYTES * 3 / 4);
    let mut lines = Vec::new();
    for slice in bytes.split(|&b| b == b'\n').rev() {
        let line = String::from_utf8_lossy(slice);
        let trimmed = line.trim();
        // A newer taskvoice's records are kept for it; only damaged lines go.
        if trimmed.is_empty()
            || matches!(
                from_json::<PerfRecord>(trimmed.as_bytes(), PERF_FORMAT),
                Err(ReadError::Invalid)
            )
        {
            continue;
        }
        if lines.len() >= KEEP_ROTATED_LINES {
            break;
        }
        let Some(left) = remaining.checked_sub(trimmed.len() + 1) else {
            break;
        };
        remaining = left;
        lines.push(trimmed.to_owned());
    }
    lines.reverse();
    let mut kept = lines.join("\n");
    if !kept.is_empty() {
        kept.push('\n');
    }
    // A power cut may undo the rotation, keeping the longer log: timings only.
    write_file_atomic_with(
        path,
        kept.as_bytes(),
        FileAccess::Private,
        Durability::Crash,
    )
}

/// Receipts only need the latest valid records. Reports still read the entire history.
pub(super) fn badge_history(state_dir: &Path) -> Vec<PerfRecord> {
    let Ok(bytes) = fs::read(perf_log_path(state_dir)) else {
        return Vec::new();
    };
    let mut recent: Vec<_> = bytes
        .split(|&b| b == b'\n')
        .rev()
        .filter_map(|slice| {
            let line = String::from_utf8_lossy(slice);
            from_json(line.trim().as_bytes(), PERF_FORMAT).ok()
        })
        .take(BADGE_HISTORY)
        .collect();
    recent.reverse();
    recent
}

/// All records in `perf.jsonl`, oldest first, skipping lines that do not parse.
pub fn load_perf_records(state_dir: &Path) -> Vec<PerfRecord> {
    load_perf_log(state_dir).records
}

/// What `perf.jsonl` holds for this version.
pub(crate) struct PerfLog {
    /// The records this version reads, oldest first. Damaged lines are skipped.
    pub(crate) records: Vec<PerfRecord>,
    /// How many records a newer taskvoice wrote, which this version cannot read. The report
    /// says so instead of leaving them out silently.
    pub(crate) newer: usize,
}

/// Read `perf.jsonl`: the records this version reads, and how many are from a newer taskvoice.
pub(crate) fn load_perf_log(state_dir: &Path) -> PerfLog {
    let mut log = PerfLog {
        records: Vec::new(),
        newer: 0,
    };
    let Ok(bytes) = fs::read(perf_log_path(state_dir)) else {
        return log;
    };
    for slice in bytes.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(slice);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match from_json::<PerfRecord>(trimmed.as_bytes(), PERF_FORMAT) {
            Ok(record) => log.records.push(record),
            Err(ReadError::Newer(_)) => log.newer += 1,
            Err(ReadError::Invalid) => {}
        }
    }
    log
}

#[derive(Debug, Clone, Serialize)]
pub struct StageStats {
    pub count: usize,
    pub p50_ms: u64,
    pub p90_ms: u64,
    pub max_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PerfSummary {
    pub runs: usize,
    pub total: Option<StageStats>,
    pub encode: Option<StageStats>,
    pub asr: Option<StageStats>,
    pub snapshot: Option<StageStats>,
    pub llm: Option<StageStats>,
    pub commit: Option<StageStats>,
    pub avg_asr_rtf: Option<f64>,
    pub avg_llm_tok_per_sec: Option<f64>,
    pub repair_rate_pct: f64,
    pub fallback_rate_pct: f64,
    pub hint: Option<String>,
}

#[cfg(test)]
pub(crate) fn summarize_perf(
    records: &[PerfRecord],
    since_days: Option<i64>,
    last_n: Option<usize>,
) -> PerfSummary {
    // Keep this public helper total even when a library caller bypasses CLI validation.
    let cutoff = since_days.map(|days| {
        ChronoDuration::try_days(days)
            .and_then(|duration| Utc::now().checked_sub_signed(duration))
            .unwrap_or(if days < 0 {
                DateTime::<Utc>::MAX_UTC
            } else {
                DateTime::<Utc>::MIN_UTC
            })
    });
    summarize_selected(&select_perf_records(records, cutoff, last_n))
}

/// Apply the time window before the count limit and return the newest matching record first.
pub(crate) fn select_perf_records(
    records: &[PerfRecord],
    cutoff: Option<DateTime<Utc>>,
    last_n: Option<usize>,
) -> Vec<&PerfRecord> {
    records
        .iter()
        .rev()
        .filter(|record| cutoff.is_none_or(|cutoff| record.ts >= cutoff))
        .take(last_n.unwrap_or(usize::MAX))
        .collect()
}

pub(crate) fn summarize_selected(filtered: &[&PerfRecord]) -> PerfSummary {
    let runs = filtered.len();
    let stats_of = |vals: Vec<u64>| -> Option<StageStats> {
        if vals.is_empty() {
            return None;
        }
        Some(StageStats {
            count: vals.len(),
            p50_ms: percentile(&vals, 50),
            p90_ms: percentile(&vals, 90),
            max_ms: *vals.iter().max().unwrap_or(&0),
        })
    };

    let total = stats_of(filtered.iter().map(|r| r.total_machine_ms).collect());
    let encode = stats_of(filtered.iter().filter_map(|r| r.ms.encode).collect());
    let asr = stats_of(filtered.iter().filter_map(|r| r.ms.asr).collect());
    let snapshot = stats_of(filtered.iter().filter_map(|r| r.ms.snapshot).collect());
    let llm = stats_of(filtered.iter().filter_map(|r| r.ms.llm).collect());
    let commit = stats_of(filtered.iter().filter_map(|r| r.ms.commit).collect());

    let rtfs: Vec<f64> = filtered.iter().filter_map(|r| r.asr_rtf()).collect();
    let avg_asr_rtf = (!rtfs.is_empty()).then(|| rtfs.iter().sum::<f64>() / (rtfs.len() as f64));

    let tps_vals: Vec<f64> = filtered
        .iter()
        .filter_map(|r| r.llm_tok_per_sec())
        .collect();
    let avg_llm_tok_per_sec =
        (!tps_vals.is_empty()).then(|| tps_vals.iter().sum::<f64>() / (tps_vals.len() as f64));

    let repairs = filtered.iter().filter(|r| r.llm_repaired).count();
    let fallbacks = filtered.iter().filter(|r| r.llm_fallback).count();
    let repair_rate_pct = if runs == 0 {
        0.0
    } else {
        (repairs as f64) * 100.0 / (runs as f64)
    };
    let fallback_rate_pct = if runs == 0 {
        0.0
    } else {
        (fallbacks as f64) * 100.0 / (runs as f64)
    };

    let hint = if let (Some(t), Some(l)) = (&total, &llm)
        && t.p50_ms > 1500
        && u128::from(l.p50_ms) * 100 >= u128::from(t.p50_ms) * 65
    {
        Some(
            "LLM dominates median latency (>65%) — consider `llm.disable_thinking = true` for local reasoning models."
                .to_string(),
        )
    } else if repair_rate_pct >= 15.0 {
        Some(
            "High LLM JSON repair rate (>=15%) — check model prompt adherence or configure a stronger structuring model."
                .to_string(),
        )
    } else if let Some(c) = &commit
        && c.p50_ms > 500
    {
        Some(
            "Taskwarrior commit p50 > 500ms — check slow Taskwarrior hooks or sync overhead."
                .to_string(),
        )
    } else {
        None
    };

    PerfSummary {
        runs,
        total,
        encode,
        asr,
        snapshot,
        llm,
        commit,
        avg_asr_rtf,
        avg_llm_tok_per_sec,
        repair_rate_pct,
        fallback_rate_pct,
        hint,
    }
}

pub fn percentile(values: &[u64], pct: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) * pct.min(100)) / 100;
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::presentation::{format_receipt_perf_badge, render_perf_report};
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn extreme_telemetry_and_lookbacks_dont_wrap() {
        let mut metrics = RunMetrics::new("record");
        metrics.ms.asr = Some(100);
        metrics.ms.llm = Some(u64::MAX);
        let record = metrics.into_record("ok");
        assert_eq!(record.total_machine_ms, u64::MAX);
        let summary = summarize_perf(&[record], Some(i64::MAX), None);
        assert_eq!(summary.total.unwrap().p50_ms, u64::MAX);
        assert!(summary.hint.unwrap().contains("LLM"));
    }

    #[test]
    fn a_key_pasted_into_a_model_setting_is_not_recorded() {
        let mut metrics = RunMetrics::new("meeting");
        // Assembled so that secret scanners don't take the fixture for a real key.
        metrics.llm_model = Some(concat!("sk", "-proj-MODELKEY0123456789abcdefXYZ").into());
        metrics.asr_model = Some("whisper-large-v3".into());
        let record = metrics.into_record("ok");
        assert_eq!(
            record.llm_model.as_deref(),
            Some(crate::config::HIDDEN_MODEL)
        );
        assert_eq!(record.asr_model.as_deref(), Some("whisper-large-v3"));
    }

    #[test]
    fn perf_record_roundtrip_summary_and_anomaly_badge() {
        let tmp = TempDir::new().unwrap();
        for ms in [400, 420, 450, 410] {
            let mut m = RunMetrics::new("record");
            m.asr_model = Some("whisper".into());
            m.llm_model = Some("qwen4".into());
            m.audio_secs = Some(2.0);
            m.completion_tokens = Some(100);
            m.ms.asr = Some(200);
            m.ms.llm = Some(ms);
            m.ms.commit = Some(80);
            record_perf(tmp.path(), true, &m.into_record("committed"));
        }

        let loaded = load_perf_records(tmp.path());
        assert_eq!(loaded.len(), 4);

        let summary = summarize_perf(&loaded, Some(7), None);
        assert_eq!(summary.runs, 4);
        assert_eq!(summary.asr.as_ref().unwrap().p50_ms, 200);
        assert!(summary.avg_asr_rtf.unwrap() < 0.2);
        assert!(summary.avg_llm_tok_per_sec.unwrap() > 200.0);

        // Slow LLM outlier should trigger amber anomaly callout in receipt badge.
        let mut slow = RunMetrics::new("record");
        slow.asr_model = Some("whisper".into());
        slow.llm_model = Some("qwen4".into());
        slow.ms.asr = Some(200);
        slow.ms.llm = Some(2200);
        slow.ms.commit = Some(80);
        let badge = format_receipt_perf_badge(&slow.into_record("committed"), &loaded, false);
        assert!(badge.contains("llm 2.2s ▲"));

        let report = render_perf_report(&summary, &[680, 700, 730, 690], false);
        assert!(report.contains("◆ taskvoice perf"));
        assert!(report.contains("ASR RTF"));
        // Human labels, not field names (UX-26).
        assert!(report.contains("replies repaired"), "{report}");
        assert!(report.contains("kept as one task"), "{report}");
        assert!(!report.contains("fallback"), "{report}");
    }

    #[test]
    fn the_timings_line_uses_words_not_field_names() {
        let mut run = RunMetrics::new("record");
        run.ms.mic_open = Some(12);
        run.ms.sync_md = Some(3);
        let line =
            super::presentation::format_timings_waterfall(&run.into_record("committed"), false);
        assert!(line.contains("mic open 12ms"), "{line}");
        assert!(line.contains("markdown sync 3ms"), "{line}");
        assert!(!line.contains('_'), "{line}");
    }

    #[test]
    fn badge_uses_the_last_valid_records_and_reports_keep_older_runs() {
        let tmp = TempDir::new().unwrap();
        let path = perf_log_path(tmp.path());
        let record = RunMetrics::new("ask").into_record("ok");
        record_perf(tmp.path(), false, &record);
        assert!(!path.exists());
        let mut lines = String::new();
        for i in 0..25 {
            lines.push_str(&format!(r#"{{"ts":"2026-01-01T00:00:00Z","cmd":"ask","outcome":"ok","ms":{{}},"total_machine_ms":{i}}}"#));
            lines.push_str("\n\nbroken line\n");
        }
        fs::write(&path, lines).unwrap();
        let recent = badge_history(tmp.path());
        assert_eq!(recent.len(), BADGE_HISTORY);
        assert_eq!(recent.first().unwrap().total_machine_ms, 5);
        assert_eq!(recent.last().unwrap().total_machine_ms, 24);
        assert_eq!(load_perf_records(tmp.path()).len(), 25);
    }

    /// Rotation drops damaged lines but keeps what a newer taskvoice wrote, for that version.
    #[test]
    fn rotation_keeps_records_a_newer_taskvoice_wrote() {
        let tmp = TempDir::new().unwrap();
        let path = perf_log_path(tmp.path());
        let newer = r#"{"v":2,"cmd":"inbox","renamed":true}"#;
        fs::write(&path, format!("{newer}\nnot json\n")).unwrap();
        rotate_perf_log(&path, MAX_PERF_FILE_BYTES).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{newer}\n"));
        let log = load_perf_log(tmp.path());
        assert_eq!((log.records.len(), log.newer), (0, 1));
    }

    #[test]
    fn rotation_bounds_bytes_and_rows_and_leaves_room_for_appends() {
        let tmp = TempDir::new().unwrap();
        let path = perf_log_path(tmp.path());
        let mut record = RunMetrics::new("ask").into_record("ok");
        for width in [0, 500] {
            record.project = Some("x".repeat(width));
            let line = format!("{}\n", to_json_line(&record, PERF_FORMAT).unwrap());
            fs::write(&path, line.repeat(MAX_PERF_FILE_BYTES / line.len())).unwrap();
            record_perf(tmp.path(), true, &record);
            let bytes = fs::metadata(&path).unwrap().len() as usize;
            assert!(bytes <= MAX_PERF_FILE_BYTES * 3 / 4 + line.len());
            let rows = load_perf_records(tmp.path()).len();
            assert!(rows > 1 && rows <= KEEP_ROTATED_LINES + 1);
            if width == 0 {
                assert_eq!(rows, KEEP_ROTATED_LINES + 1);
            }
            record_perf(tmp.path(), true, &record);
            assert_eq!(
                fs::metadata(&path).unwrap().len() as usize,
                bytes + line.len()
            );
        }
        let before = fs::read(&path).unwrap();
        record.project = Some("x".repeat(MAX_PERF_FILE_BYTES));
        record_perf(tmp.path(), true, &record);
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn concurrent_perf_writers_preserve_all_records_under_lock() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        let mut m = RunMetrics::new("bench");
                        m.ms.llm = Some((t * 100 + i) as u64);
                        record_perf(&d, true, &m.into_record("ok"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let loaded = load_perf_records(&dir);
        assert_eq!(loaded.len(), 80);
    }
}
