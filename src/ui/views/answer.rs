//! `taskvoice ask`: the thinking spinner and the lightly styled Markdown answer.

use super::hints::{ESSENTIAL, KeyHint, render_key_hints};
use super::text::{Run, display_width, fit_width, flow, spinner_glyph};
use super::{Progress, RenderEnv};
use crate::ui::{sanitize_display_text, style};

/// Render the `taskvoice ask` thinking spinner, under the `question` unless that is on the screen
/// already ([`render_spoken_question`]).
pub fn render_thinking_frame(
    progress: Progress<'_>,
    question: Option<&str>,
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
    let spin = style::cyan(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(model);
    let safe_scope = sanitize_display_text(scope);
    let room = width.saturating_sub(2);
    let question = question.map(|question| {
        let text = format!("? {}", sanitize_display_text(question));
        format!("  {}", style::muted(color, &fit_width(&text, room)))
    });
    // Narrow: the scope goes first, then the model name.
    let querying = format!("Answering · {safe_model} · {secs}");
    let scope_badge = format!("[{safe_scope}]");
    let status = if display_width(&format!("  · {querying}  {scope_badge}")) <= width {
        format!(
            "  {spin} {}  {}",
            style::muted(color, &querying),
            style::muted(color, &scope_badge)
        )
    } else if display_width(&format!("  · {querying}")) <= width {
        format!("  {spin} {}", style::muted(color, &querying))
    } else {
        format!(
            "  {spin} {}",
            style::muted(
                color,
                &fit_width(&format!("Answering · {secs}"), room.saturating_sub(2))
            )
        )
    };
    let leave = KeyHint::new("[Esc] leave", ESSENTIAL);
    question
        .into_iter()
        .chain([status, render_key_hints(&[leave], width, color)])
        .collect()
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

    let mut out = vec![render_answer_header(scope), String::new()];
    out.extend(markdown.lines().map(|line| render_answer_line(line, true)));
    out.join("\n")
}

/// The first line of a coloured `taskvoice ask` answer: `◆ taskvoice ask [scope]`.
pub fn render_answer_header(scope: &str) -> String {
    let safe_scope = sanitize_display_text(scope);
    format!(
        "{} {}",
        style::cyan(true, "◆ taskvoice ask"),
        style::purple(true, &format!("[{safe_scope}]"))
    )
}

/// A spoken question as speech-to-text understood it, whole, to stay above its answer.
pub(crate) fn render_spoken_question(question: &str, env: RenderEnv) -> Vec<String> {
    let text = sanitize_display_text(question.trim());
    let lead = format!("  {} ", style::dim(env.color, "?"));
    let runs = [Run::words(&text, style::muted).gap(0)];
    flow(&lead, &runs, 4, env.width, env.color)
}

/// One line of a `taskvoice ask` answer, sanitized, and lightly styled when `color` is set, so
/// an answer can be shown line by line as it arrives.
pub fn render_answer_line(line: &str, color: bool) -> String {
    let clean = sanitize_display_text(line);
    let trimmed = clean.trim_end();
    if !color {
        return trimmed.to_string();
    }
    if let Some(h) = trimmed.strip_prefix("### ") {
        style::cyan(true, h)
    } else if let Some(h) = trimmed.strip_prefix("## ") {
        style::cyan(true, h)
    } else if let Some(h) = trimmed.strip_prefix("# ") {
        style::white_bold(true, h)
    } else if let Some(bullet) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
    {
        format!(
            "  {} {}",
            style::green(true, "•"),
            highlight_inline_tokens(bullet)
        )
    } else {
        highlight_inline_tokens(trimmed)
    }
}

/// Style matched inline code (`` `...` ``), bold (`**...**`), emphasis (`*...*`, in italics)
/// and task IDs (`#42`) without bleeding color when a delimiter is unmatched.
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

        let before = line[..line.len() - rest.len()].chars().next_back();
        if let Some((emphasis, after)) = single_emphasis(rest, before) {
            out.push_str(&style::paint(true, "3", emphasis));
            rest = after;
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

/// The emphasized text and what follows it when `rest` starts with `*text*` that Markdown reads
/// as emphasis: the opening star follows no letter or digit (`before`) and comes right before
/// text, the closing one comes right after text and before no letter, digit or star, and no
/// code span lies between. So `2 * 3 * 4`, `*.rs`, `a*b*c` and `**` stay as written.
fn single_emphasis(rest: &str, before: Option<char>) -> Option<(&str, &str)> {
    let inner = rest.strip_prefix('*')?;
    let first = inner.chars().next()?;
    if first.is_whitespace() || first == '*' || before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    for (at, ch) in inner.char_indices().skip(1) {
        match ch {
            '`' => return None,
            '*' => {
                let text = &inner[..at];
                let after = &inner[at + 1..];
                let closes = !text.ends_with(char::is_whitespace)
                    && !after.starts_with(|c: char| c.is_alphanumeric() || c == '*');
                if closes {
                    return Some((text, after));
                }
            }
            _ => {}
        }
    }
    None
}
