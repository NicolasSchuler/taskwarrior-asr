//! `taskvoice ask`: the thinking spinner and the lightly styled Markdown answer.

use super::text::{display_width, fit_width, spinner_glyph};
use super::{Progress, RenderEnv};
use crate::ui::{sanitize_display_text, style};

/// Render the `taskvoice ask` thinking spinner.
pub fn render_thinking_frame(
    progress: Progress<'_>,
    question: &str,
    scope: &str,
    env: RenderEnv,
) -> Vec<String> {
    let Progress {
        tick,
        model,
        elapsed,
    } = progress;
    let RenderEnv {
        width,
        color,
        animations,
        ..
    } = env;
    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_q = sanitize_display_text(question);
    let safe_model = sanitize_display_text(model);
    let safe_scope = sanitize_display_text(scope);
    let room = width.saturating_sub(2);
    let q_line = format!(
        "  {}",
        style::dim(color, &fit_width(&format!("? {safe_q}"), room))
    );
    // Narrow: the scope goes first, then the model name.
    let querying = format!("Querying {safe_model} · {secs}");
    let scope_badge = format!("[{safe_scope}]");
    let status = if display_width(&format!("  · {querying}  {scope_badge}")) <= width {
        format!(
            "  {spin} {}  {}",
            style::muted(color, &querying),
            style::purple(color, &scope_badge)
        )
    } else if display_width(&format!("  · {querying}")) <= width {
        format!("  {spin} {}", style::muted(color, &querying))
    } else {
        format!(
            "  {spin} {}",
            style::muted(
                color,
                &fit_width(&format!("Querying · {secs}"), room.saturating_sub(2))
            )
        )
    };
    vec![q_line, status]
}

/// A `taskvoice ask` answer for the terminal: Markdown lightly styled when `color` is set,
/// otherwise only sanitized line by line.
pub fn render_markdown_answer(markdown: &str, scope: &str, color: bool) -> String {
    if !color {
        return markdown
            .lines()
            .map(sanitize_display_text)
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
    }

    let safe_scope = sanitize_display_text(scope);
    let mut out = Vec::new();
    out.push(format!(
        "{} {}",
        style::cyan_bold(true, "◆ taskvoice ask"),
        style::purple(true, &format!("[{safe_scope}]"))
    ));
    out.push(String::new());

    for line in markdown.lines() {
        let clean = sanitize_display_text(line);
        let trimmed = clean.trim_end();
        if let Some(h) = trimmed.strip_prefix("### ") {
            out.push(style::cyan_bold(true, h));
        } else if let Some(h) = trimmed.strip_prefix("## ") {
            out.push(style::cyan_bold(true, h));
        } else if let Some(h) = trimmed.strip_prefix("# ") {
            out.push(style::white_bold(true, h));
        } else if let Some(bullet) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            out.push(format!(
                "  {} {}",
                style::green(true, "•"),
                highlight_inline_tokens(bullet)
            ));
        } else {
            out.push(highlight_inline_tokens(trimmed));
        }
    }

    out.join("\n")
}

/// Style matched inline code (`` `...` ``), bold (`**...**`), and task IDs (`#42`)
/// without bleeding color when a delimiter is unmatched.
fn highlight_inline_tokens(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut rest = line;

    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(end) = after_tick.find('`') {
                let code = &after_tick[..end];
                out.push_str(&style::cyan(true, code));
                rest = &after_tick[end + 1..];
                continue;
            }
            out.push('`');
            rest = after_tick;
            continue;
        }

        if let Some(after_stars) = rest.strip_prefix("**") {
            if let Some(end) = after_stars.find("**")
                && end > 0
            {
                let bold_txt = &after_stars[..end];
                out.push_str(&style::white_bold(true, bold_txt));
                rest = &after_stars[end + 2..];
                continue;
            }
            out.push_str("**");
            rest = after_stars;
            continue;
        }

        if let Some(after_hash) = rest.strip_prefix('#') {
            let digits_len = after_hash
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits_len > 0 {
                let token = &rest[..1 + digits_len];
                out.push_str(&style::green(true, token));
                rest = &after_hash[digits_len..];
                continue;
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    out
}
