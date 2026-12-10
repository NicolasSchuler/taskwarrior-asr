//! Local performance telemetry: one [`PerfRecord`] per capture appended to `perf.jsonl` in the
//! state directory, the timing badge on receipts, `--timings`, and the `taskvoice perf` report.
//!
//! Records are written only when `behavior.record_metrics` is on, and recording never fails a
//! command: every I/O error is ignored. Records hold timings, counts, model names and the project
//! name; they must never hold transcript text, task descriptions or credentials. Writers
//! serialize on `perf.lock` (`flock`); readers take no lock and skip lines that do not parse.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{ensure_private_dir, open_private_append, write_private_file_atomic};
use crate::ui::style;
use crate::ui::waveform::level_to_bar;

/// Size of `perf.jsonl` above which the next append first trims it.
const MAX_PERF_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Newest records kept when `perf.jsonl` is trimmed.
const KEEP_ROTATED_LINES: usize = 5_000;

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
    /// Time spent waiting for the Taskwarrior workspace snapshot. It is fetched concurrently,
    /// so this is at most its own fetch time and often much less.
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
        self.encode.unwrap_or(0)
            + self.asr.unwrap_or(0)
            + self.snapshot.unwrap_or(0)
            + self.llm.unwrap_or(0)
            + self.commit.unwrap_or(0)
            + self.sync_md.unwrap_or(0)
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
    pub process_start: Instant,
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
    pub fn new(cmd: impl Into<String>, process_start: Instant) -> Self {
        Self {
            process_start,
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
            asr_model: self.asr_model,
            llm_model: self.llm_model,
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

/// `perf.jsonl` in the state directory.
pub fn perf_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("perf.jsonl")
}

struct PerfLockGuard {
    file: File,
}

impl Drop for PerfLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: file descriptor is owned by this guard.
            unsafe {
                let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn acquire_perf_lock(state_dir: &Path) -> std::io::Result<PerfLockGuard> {
    ensure_private_dir(state_dir)?;
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(state_dir.join("perf.lock"))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: valid file descriptor owned by this guard.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(PerfLockGuard { file })
}

/// Append `record` to `perf.jsonl` (mode `0600`) under `perf.lock` when `enabled`. A file larger
/// than `MAX_PERF_FILE_BYTES` is first trimmed to its newest `KEEP_ROTATED_LINES` lines. All
/// errors are ignored.
pub fn record_perf(state_dir: &Path, enabled: bool, record: &PerfRecord) {
    if !enabled {
        return;
    }
    let Ok(_lock) = acquire_perf_lock(state_dir) else {
        return;
    };
    let path = perf_log_path(state_dir);
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() > MAX_PERF_FILE_BYTES
    {
        let _ = rotate_perf_log(&path);
    }
    let Ok(line) = serde_json::to_string(record) else {
        return;
    };
    if let Ok(mut file) = open_private_append(&path) {
        let _ = writeln!(file, "{line}");
    }
}

fn rotate_perf_log(path: &Path) -> std::io::Result<()> {
    let raw = fs::read_to_string(path)?;
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let keep_from = lines.len().saturating_sub(KEEP_ROTATED_LINES);
    let mut kept = lines[keep_from..].join("\n");
    if !kept.is_empty() {
        kept.push('\n');
    }
    write_private_file_atomic(path, kept.as_bytes(), true)
}

/// All records in `perf.jsonl`, oldest first, skipping lines that do not parse.
pub fn load_perf_records(state_dir: &Path) -> Vec<PerfRecord> {
    let path = perf_log_path(state_dir);
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<PerfRecord>(l).ok())
        .collect()
}

/// Format the receipt's timing badge (`1.4s`). It adds an amber note for ASR or LLM time that is
/// anomalous against the last 20 records with the same model (see `is_anomalous`), a commit over
/// 500 ms, or an LLM repair or fallback.
pub fn format_receipt_perf_badge(
    current: &PerfRecord,
    history: &[PerfRecord],
    color: bool,
) -> String {
    let total_secs = (current.total_machine_ms as f64) / 1000.0;
    let mut parts = vec![style::dim(color, &format!("{total_secs:.1}s"))];

    let recent: Vec<&PerfRecord> = history.iter().rev().take(20).collect();

    if let Some(asr_ms) = current.ms.asr {
        let past: Vec<u64> = recent
            .iter()
            .filter(|r| r.asr_model == current.asr_model)
            .filter_map(|r| r.ms.asr)
            .collect();
        if is_anomalous(asr_ms, &past) {
            parts.push(style::amber(
                color,
                &format!("asr {:.1}s ▲", (asr_ms as f64) / 1000.0),
            ));
        }
    }

    if let Some(llm_ms) = current.ms.llm {
        let past: Vec<u64> = recent
            .iter()
            .filter(|r| r.llm_model == current.llm_model)
            .filter_map(|r| r.ms.llm)
            .collect();
        if is_anomalous(llm_ms, &past) {
            parts.push(style::amber(
                color,
                &format!("llm {:.1}s ▲", (llm_ms as f64) / 1000.0),
            ));
        }
    }

    if let Some(tw_ms) = current.ms.commit
        && tw_ms > 500
    {
        parts.push(style::amber(
            color,
            &format!("tw {:.1}s ▲", (tw_ms as f64) / 1000.0),
        ));
    }

    if current.llm_fallback {
        parts.push(style::amber(color, "fallback"));
    } else if current.llm_repaired {
        parts.push(style::amber(color, "llm 2 attempts"));
    }

    parts.join(" · ")
}

/// More than 1.5 times the median and more than 300 ms above it; with fewer than three past
/// values, 4 s or more.
fn is_anomalous(value_ms: u64, history_ms: &[u64]) -> bool {
    if history_ms.len() < 3 {
        return value_ms >= 4_000;
    }
    let med = percentile(history_ms, 50);
    value_ms > med.saturating_add(300) && (value_ms as f64) > (med as f64) * 1.5
}

/// Format a detailed per-stage timing breakdown for `--timings`.
pub fn format_timings_waterfall(rec: &PerfRecord, color: bool) -> String {
    let mut stages = Vec::new();
    if let Some(v) = rec.ms.mic_open {
        stages.push(format!("mic_open {v}ms"));
    }
    if let Some(v) = rec.ms.encode {
        stages.push(format!("encode {v}ms"));
    }
    if let Some(v) = rec.ms.asr {
        let rtf = rec
            .asr_rtf()
            .map(|r| format!(" (rtf {r:.2}x)"))
            .unwrap_or_default();
        stages.push(format!("asr {v}ms{rtf}"));
    }
    if let Some(v) = rec.ms.snapshot {
        stages.push(format!("snapshot {v}ms"));
    }
    if let Some(v) = rec.ms.llm {
        let tps = rec
            .llm_tok_per_sec()
            .map(|t| format!(" ({t:.0} tok/s)"))
            .unwrap_or_default();
        stages.push(format!("llm {v}ms{tps}"));
    }
    if let Some(v) = rec.ms.commit {
        stages.push(format!("commit {v}ms ({} task calls)", rec.task_calls));
    }
    if let Some(v) = rec.ms.sync_md {
        stages.push(format!("sync_md {v}ms"));
    }
    let header = style::cyan(color, "timings:");
    format!(
        "{header} {}  [total {:.2}s]",
        stages.join(" · "),
        (rec.total_machine_ms as f64) / 1000.0
    )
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

pub fn summarize_perf(
    records: &[PerfRecord],
    since_days: Option<i64>,
    last_n: Option<usize>,
) -> PerfSummary {
    let cutoff = since_days.map(|d| Utc::now() - ChronoDuration::days(d));
    let mut filtered: Vec<&PerfRecord> = records
        .iter()
        .filter(|r| cutoff.is_none_or(|c| r.ts >= c))
        .collect();
    if let Some(n) = last_n
        && filtered.len() > n
    {
        filtered = filtered[filtered.len() - n..].to_vec();
    }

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
        && l.p50_ms * 100 / t.p50_ms.max(1) >= 65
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

pub fn render_perf_report(summary: &PerfSummary, recent_totals: &[u64], color: bool) -> String {
    if summary.runs == 0 {
        return "No performance telemetry recorded yet. Run a voice or text capture first."
            .to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {}",
        style::cyan_bold(color, "◆ taskvoice perf"),
        style::dim(
            color,
            &format!("· {}", crate::ui::count_noun(summary.runs, "run", "runs"))
        )
    ));
    lines.push(String::new());
    lines.push(format!(
        "  {}",
        style::dim(
            color,
            &format!(
                "{:<12} {:>8} {:>8} {:>8}  {:>5}",
                "STAGE", "P50", "P90", "MAX", "N"
            )
        )
    ));

    for (name, st_opt) in [
        ("total", &summary.total),
        ("encode", &summary.encode),
        ("asr", &summary.asr),
        ("snapshot", &summary.snapshot),
        ("llm", &summary.llm),
        ("commit", &summary.commit),
    ] {
        if let Some(st) = st_opt {
            lines.push(format!(
                "  {:<12} {:>8} {:>8} {:>8}  {:>5}",
                style::white_bold(color, name),
                fmt_ms(st.p50_ms),
                fmt_ms(st.p90_ms),
                fmt_ms(st.max_ms),
                st.count
            ));
        }
    }

    let mut extras = Vec::new();
    if let Some(rtf) = summary.avg_asr_rtf {
        extras.push(format!("ASR RTF {rtf:.2}x"));
    }
    if let Some(tps) = summary.avg_llm_tok_per_sec {
        extras.push(format!("LLM {tps:.0} tok/s"));
    }
    extras.push(format!("repair {:.0}%", summary.repair_rate_pct));
    extras.push(format!("fallback {:.0}%", summary.fallback_rate_pct));
    lines.push(String::new());
    lines.push(format!("  {}", style::muted(color, &extras.join(" · "))));

    if !recent_totals.is_empty() {
        let spark = render_sparkline(recent_totals);
        lines.push(format!(
            "  {} {}",
            style::dim(color, "recent trend:"),
            style::cyan(color, &spark)
        ));
    }

    if let Some(hint) = &summary.hint {
        lines.push(format!("  {} {}", style::amber(color, "hint:"), hint));
    }

    lines.join("\n")
}

fn render_sparkline(values: &[u64]) -> String {
    let slice = if values.len() > 24 {
        &values[values.len() - 24..]
    } else {
        values
    };
    let max = slice.iter().copied().max().unwrap_or(1).max(1) as f32;
    slice
        .iter()
        .map(|&v| level_to_bar((v as f32) / max))
        .collect()
}

fn fmt_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2}s", (ms as f64) / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

pub fn percentile(values: &[u64], pct: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn perf_record_roundtrip_summary_and_anomaly_badge() {
        let tmp = TempDir::new().unwrap();
        for ms in [400, 420, 450, 410] {
            let mut m = RunMetrics::new("record", Instant::now());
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
        let mut slow = RunMetrics::new("record", Instant::now());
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
                        let mut m = RunMetrics::new("bench", Instant::now());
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
