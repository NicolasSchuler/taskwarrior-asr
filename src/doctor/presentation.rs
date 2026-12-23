//! Terminal rendering of `taskvoice doctor`: the checklist, drawn live while the checks run and
//! once more as the final table, and the "Next steps" block under it. Both read the same typed
//! rows as `--json`; like the other views they only build lines of text.

use super::{CheckStatus, DoctorCheckResult};
use crate::ui::views::{RenderEnv, spinner_glyph, wrap_words};
use crate::ui::{sanitize_display_text, style};

/// Columns before a doctor row's detail: indent, icon, space, 18-column label, two spaces.
const DOCTOR_DETAIL_COLUMN: usize = 24;

/// Live checks and the final checklist read the same typed rows as JSON. Each row shows its
/// summary: the detail without the advice that `doctor` lists under "Next steps".
pub(crate) fn render_doctor_checks(
    rows: &[DoctorCheckResult],
    tick: usize,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        width,
        color,
        animations,
        ..
    } = env;
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(style::cyan(color, "◆ taskvoice doctor"));
    lines.push(String::new());

    for row in rows {
        let icon = match row.status {
            CheckStatus::Pending => style::dim(color, "○"),
            CheckStatus::Running => style::cyan(color, spinner_glyph(tick, animations)),
            CheckStatus::Pass => style::green(color, "✓"),
            CheckStatus::Warn => style::amber(color, "⚠"),
            CheckStatus::Fail => style::red(color, "✗"),
            CheckStatus::Skip => style::muted(color, "○"),
        };
        let label = format!("{:<18}", row.name);
        let paint = |text: &str| match row.status {
            CheckStatus::Fail => style::red(color, text),
            // The ⚠ carries the colour; the sentence stays readable on any background.
            CheckStatus::Warn => style::muted(color, text),
            CheckStatus::Pass | CheckStatus::Skip => style::muted(color, text),
            _ => style::muted(color, text),
        };
        let detail_width = width.saturating_sub(DOCTOR_DETAIL_COLUMN).max(16);
        let wrapped = wrap_words(&sanitize_display_text(&row.summary), detail_width);
        let mut wrapped = wrapped.iter();
        lines.push(format!(
            "  {icon} {}  {}",
            style::white_bold(color, &label),
            paint(wrapped.next().map(String::as_str).unwrap_or_default())
        ));
        for continuation in wrapped {
            lines.push(format!(
                "{}{}",
                " ".repeat(DOCTOR_DETAIL_COLUMN),
                paint(continuation)
            ));
        }
    }
    lines
}

/// The "Next steps" block under the table: what to do about each failure, then each warning,
/// with the command on a line of its own. Empty when there is nothing to do.
pub(crate) fn render_next_steps(
    checks: &[DoctorCheckResult],
    color: bool,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let in_order = [CheckStatus::Fail, CheckStatus::Warn]
        .into_iter()
        .flat_map(|status| checks.iter().filter(move |check| check.status == status));
    let text_width = width.saturating_sub(4).max(20);
    for check in in_order {
        for step in &check.next_steps {
            if lines.is_empty() {
                lines.push(String::new());
                lines.push(style::white_bold(color, "Next steps"));
            }
            let text = sanitize_display_text(&format!("{}: {}", check.name, step.text));
            for (i, line) in wrap_words(&text, text_width).iter().enumerate() {
                let bullet = if i == 0 { "  • " } else { "    " };
                lines.push(format!("{bullet}{line}"));
            }
            if let Some(command) = &step.command {
                lines.push(format!(
                    "    {}",
                    style::cyan(color, &sanitize_display_text(command))
                ));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;

    #[test]
    fn the_checklist_names_the_command_and_each_check() {
        let doc = render_doctor_checks(
            &[DoctorCheckResult::new(
                "ASR endpoint",
                CheckStatus::Running,
                "probing…",
            )],
            0,
            RenderEnv::plain(80),
        )
        .join("\n");
        assert!(doc.contains("taskvoice doctor"));
        assert!(doc.contains("ASR endpoint"));
    }

    #[test]
    fn doctor_details_wrap_at_words_under_the_detail_column() {
        let detail = "set TASKVOICE_ASR_API_KEY or `asr.api_key_env` in the config file, then run taskvoice doctor again";
        let frame = render_doctor_checks(
            &[DoctorCheckResult::new(
                "ASR endpoint",
                CheckStatus::Fail,
                detail,
            )],
            0,
            RenderEnv::plain(60),
        );
        let rows = &frame[2..];
        assert!(rows.len() > 1, "{frame:?}");
        assert!(rows[0].starts_with("  ✗ ASR endpoint"), "{}", rows[0]);
        for row in rows {
            assert!(display_width(row) <= 60, "{row:?}");
        }
        for continuation in &rows[1..] {
            assert!(continuation.starts_with(&" ".repeat(DOCTOR_DETAIL_COLUMN)));
            assert!(!continuation[DOCTOR_DETAIL_COLUMN..].starts_with(' '));
        }
        let rejoined: Vec<&str> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                if i == 0 {
                    &r[DOCTOR_DETAIL_COLUMN + 2..]
                } else {
                    r.trim()
                }
            })
            .collect();
        assert_eq!(rejoined.join(" "), detail);
    }
}
