//! Render already-selected performance data for the terminal.
use super::{PerfRecord, PerfSummary};
use crate::ui::style;
use crate::ui::views::{RenderEnv, Run, flow};
use crate::ui::waveform::level_to_bar;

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
            .map(|r| format!(" ({r:.2}x realtime)"))
            .unwrap_or_default();
        stages.push(format!("speech {v}ms{rtf}"));
    }
    if let Some(v) = rec.ms.snapshot {
        stages.push(format!("snapshot {v}ms"));
    }
    if let Some(v) = rec.ms.llm {
        let tps = rec
            .llm_tok_per_sec()
            .map(|t| format!(" ({t:.0} tokens/s)"))
            .unwrap_or_default();
        stages.push(format!("model {v}ms{tps}"));
    }
    if let Some(v) = rec.ms.commit {
        stages.push(format!("save {v}ms"));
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

pub fn render_perf_report(summary: &PerfSummary, recent_totals: &[u64], env: RenderEnv) -> String {
    let RenderEnv { width, color, .. } = env;
    if summary.runs == 0 {
        return env.hanging(
            "",
            "No performance records match this window. Make a capture, or widen the window with `--days`.",
        );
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
        ("speech", &summary.asr),
        ("snapshot", &summary.snapshot),
        ("model", &summary.llm),
        ("save", &summary.commit),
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
        extras.push(format!(
            "transcribing takes {rtf:.2}× the recording's length"
        ));
    }
    if let Some(tps) = summary.avg_llm_tok_per_sec {
        extras.push(format!("language model {tps:.0} tokens/s"));
    }
    extras.push(format!("replies repaired {:.0}%", summary.repair_rate_pct));
    extras.push(format!(
        "kept as one task {:.0}%",
        summary.fallback_rate_pct
    ));
    lines.push(String::new());
    let extras_text = extras.join(" · ");
    lines.extend(flow(
        "  ",
        &[Run::words(&extras_text, style::muted).gap(0)],
        2,
        width,
        color,
    ));

    if !recent_totals.is_empty() {
        let spark = render_sparkline(recent_totals);
        lines.push(format!(
            "  {} {}",
            style::muted(color, "recent trend:"),
            style::cyan(color, &spark)
        ));
    }

    if let Some(hint) = &summary.hint {
        let lead = format!("  {} ", style::amber(color, "hint:"));
        lines.extend(flow(
            &lead,
            &[Run::words(hint, style::muted).gap(0)],
            8,
            width,
            color,
        ));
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
