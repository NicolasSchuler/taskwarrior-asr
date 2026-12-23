//! Render already-selected performance data for the terminal.
use super::{PerfRecord, PerfSummary, RunMetrics, badge_history, percentile};
use crate::ui::style;
use crate::ui::waveform::level_to_bar;
use std::path::Path;

/// The receipt's timing badge for this run, compared with the recent records in `state_dir`.
pub(crate) fn receipt_badge(state_dir: &Path, metrics: &RunMetrics, color: bool) -> String {
    let preview = metrics.clone().into_record("ok");
    format_receipt_perf_badge(&preview, &badge_history(state_dir), color)
}

/// Format the receipt's timing badge (`1.4s`). It adds an amber note for ASR or LLM time that is
/// anomalous against the last 20 records with the same model (see `is_anomalous`), a commit over
/// 500 ms, an LLM repair, or `saved word for word` when the LLM could not structure the capture.
pub fn format_receipt_perf_badge(
    current: &PerfRecord,
    history: &[PerfRecord],
    color: bool,
) -> String {
    let total_secs = (current.total_machine_ms as f64) / 1000.0;
    let mut parts = vec![style::muted(color, &format!("{total_secs:.1}s"))];

    let recent = &history[history.len().saturating_sub(super::BADGE_HISTORY)..];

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
        // The model could not structure the capture; the task holds the words as spoken.
        parts.push(style::amber(color, "saved word for word"));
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
        stages.push(format!("mic open {v}ms"));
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
        stages.push(format!("commit {v}ms"));
    }
    if let Some(v) = rec.ms.sync_md {
        stages.push(format!("markdown sync {v}ms"));
    }
    if rec.task_calls > 0 {
        stages.push(format!("{} task calls", rec.task_calls));
    }
    let header = style::cyan(color, "timings:");
    format!(
        "{header} {}  [total {:.2}s]",
        stages.join(" · "),
        (rec.total_machine_ms as f64) / 1000.0
    )
}

pub fn render_perf_report(summary: &PerfSummary, recent_totals: &[u64], color: bool) -> String {
    if summary.runs == 0 {
        return "No performance records match this window.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {}",
        style::cyan(color, "◆ taskvoice perf"),
        style::muted(
            color,
            &format!("· {}", crate::ui::count_noun(summary.runs, "run", "runs"))
        )
    ));
    lines.push(String::new());
    lines.push(format!(
        "  {}",
        style::muted(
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
                "  {} {:>8} {:>8} {:>8}  {:>5}",
                style::white_bold(color, &format!("{name:<12}")),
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
    extras.push(format!("replies repaired {:.0}%", summary.repair_rate_pct));
    extras.push(format!(
        "kept as one task {:.0}%",
        summary.fallback_rate_pct
    ));
    lines.push(String::new());
    lines.push(format!("  {}", style::muted(color, &extras.join(" · "))));

    if !recent_totals.is_empty() {
        let spark = render_sparkline(recent_totals);
        lines.push(format!(
            "  {} {}",
            style::muted(color, "recent trend:"),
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
