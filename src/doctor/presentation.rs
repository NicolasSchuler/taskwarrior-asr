//! Terminal rendering of `taskvoice doctor`: the checklist, drawn live while the checks run and
//! once more as the final table of `--all`, the shorter report with only the problems, and the
//! "Next steps" block under either. All read the same typed rows as `--json`; like the other views
//! they only build lines of text.

use super::{ASR_ROW, CheckStatus, DoctorCheckResult, LLM_ROW, NOTIFICATIONS_ROW, RETRY_ROW};
use crate::ui::views::{RenderEnv, spinner_glyph, wrap_prose, wrap_words};
use crate::ui::{count_noun, sanitize_display_text, style};

/// Columns before a doctor row's detail: indent, icon, space, 18-column label, two spaces.
const DOCTOR_DETAIL_COLUMN: usize = 24;

/// A check's name as people read it; `--json` keeps the row names scripts look for.
fn label(name: &str) -> &str {
    match name {
        ASR_ROW => "Speech server",
        LLM_ROW => "Language model",
        RETRY_ROW => "Waiting captures",
        other => other,
    }
}

const TITLE: &str = "◆ taskvoice doctor";

/// The final report without `--all`: failed checks, then warnings, then how many checks passed
/// and how many were left out. The notification test is always shown, since only the user can
/// see whether the notification appeared.
pub(crate) fn render_problems(checks: &[DoctorCheckResult], env: RenderEnv) -> Vec<String> {
    let with = |status: CheckStatus| checks.iter().filter(move |check| check.status == status);
    let mut lines = vec![style::cyan(env.color, TITLE), String::new()];
    let rows = with(CheckStatus::Fail).chain(with(CheckStatus::Warn));
    let sent = with(CheckStatus::Pass).filter(|check| check.name == NOTIFICATIONS_ROW);
    for check in rows.chain(sent) {
        lines.extend(render_check(check, 0, env));
    }
    if lines.len() > 2 {
        lines.push(String::new());
    }
    let passed = with(CheckStatus::Pass).count();
    lines.push(format!(
        "  {} {} passed",
        style::green(env.color, "✓"),
        count_noun(passed, "check", "checks")
    ));
    let skipped = with(CheckStatus::Skip).count();
    if skipped > 0 {
        lines.push(wrap_prose(
            &format!(
                "  {} {skipped} skipped or not set up",
                style::muted(env.color, "○")
            ),
            env.width,
            0,
        ));
    }
    lines
}

/// Live checks and the final checklist read the same typed rows as JSON. Each row shows its
/// summary: the detail without the advice that `doctor` lists under "Next steps".
pub(crate) fn render_doctor_checks(
    rows: &[DoctorCheckResult],
    tick: usize,
    env: RenderEnv,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(style::cyan(env.color, TITLE));
    lines.push(String::new());
    for row in rows {
        lines.extend(render_check(row, tick, env));
    }
    lines
}

/// One check: its icon, name and summary, which wraps under itself. A narrow terminal gets the
/// summary below the name.
fn render_check(row: &DoctorCheckResult, tick: usize, env: RenderEnv) -> Vec<String> {
    let RenderEnv {
        width,
        color,
        animations,
        ..
    } = env;
    let icon = match row.status {
        CheckStatus::Pending => style::dim(color, "○"),
        CheckStatus::Running => style::cyan(color, spinner_glyph(tick, animations)),
        CheckStatus::Pass => style::green(color, "✓"),
        CheckStatus::Warn => style::amber(color, "⚠"),
        CheckStatus::Fail => style::red(color, "✗"),
        CheckStatus::Skip => style::muted(color, "○"),
    };
    // The icon carries the colour of a warning; its sentence stays readable on any background.
    let paint = if row.status == CheckStatus::Fail {
        style::red
    } else {
        style::muted
    };
    let name = label(&row.name);
    let summary = sanitize_display_text(&row.summary);
    let below = width < DOCTOR_DETAIL_COLUMN + 24;
    let indent = if below { 4 } else { DOCTOR_DETAIL_COLUMN };
    let mut summary = wrap_words(&summary, width.saturating_sub(indent)).into_iter();
    let first = if below {
        format!("  {icon} {}", style::white_bold(color, name))
    } else {
        format!(
            "  {icon} {}  {}",
            style::white_bold(color, &format!("{name:<18}")),
            paint(color, &summary.next().unwrap_or_default())
        )
    };
    std::iter::once(first)
        .chain(summary.map(|line| format!("{}{}", " ".repeat(indent), paint(color, &line))))
        .collect()
}

/// The "Next steps" block under the table: what to do about each failure, then each warning,
/// with the command on a line of its own. Empty when there is nothing to do.
pub(crate) fn render_next_steps(checks: &[DoctorCheckResult], env: RenderEnv) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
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
            let text = sanitize_display_text(&format!("{}: {}", label(&check.name), step.text));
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
        assert!(doc.contains("Speech server"));
    }

    /// Problems first, then how many checks passed; what passed or was skipped is only counted.
    #[test]
    fn the_short_report_lists_problems_and_counts_the_rest() {
        let check = |name: &str, status: CheckStatus, summary: &str| {
            DoctorCheckResult::new(name, status, summary)
        };
        let mut checks = vec![
            check("Configuration", CheckStatus::Warn, "one warning"),
            check("Taskwarrior", CheckStatus::Pass, "3.4.1"),
            check(ASR_ROW, CheckStatus::Fail, "nothing answers"),
            check(LLM_ROW, CheckStatus::Pass, "answered"),
            check("Integrations", CheckStatus::Skip, "none set up"),
        ];
        assert_eq!(
            render_problems(&checks, RenderEnv::plain(80)),
            [
                "◆ taskvoice doctor",
                "",
                "  ✗ Speech server       nothing answers",
                "  ⚠ Configuration       one warning",
                "",
                "  ✓ 2 checks passed",
                "  ○ 1 skipped or not set up",
            ]
        );
        // The test notification is what `--notify` asks for, so it shows even when it passed.
        checks.retain(|check| check.status == CheckStatus::Pass);
        checks.push(check(NOTIFICATIONS_ROW, CheckStatus::Pass, "sent"));
        assert_eq!(
            render_problems(&checks, RenderEnv::plain(80)),
            [
                "◆ taskvoice doctor",
                "",
                "  ✓ Notifications       sent",
                "",
                "  ✓ 3 checks passed",
            ]
        );
    }

    #[test]
    fn a_narrow_terminal_gets_each_summary_below_its_name() {
        let rows = [DoctorCheckResult::new(
            "Taskwarrior",
            CheckStatus::Fail,
            "the program `task` was not found on your PATH",
        )];
        let lines = render_problems(&rows, RenderEnv::plain(30));
        assert_eq!(lines[2], "  ✗ Taskwarrior", "{lines:?}");
        assert!(lines[3].starts_with("    the program"), "{lines:?}");
        for line in &lines {
            assert!(display_width(line) <= 30, "{line:?}");
        }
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
        assert!(rows[0].starts_with("  ✗ Speech server"), "{}", rows[0]);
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
