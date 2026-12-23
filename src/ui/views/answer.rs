//! `taskvoice ask`: the thinking spinner, the question and the answer.

use super::hints::{ESSENTIAL, KeyHint, render_key_hints};
use super::lists::view_title;
use super::markdown::{MarkdownBlockState, render_answer_line_in};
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
    let safe_model = sanitize_display_text(crate::config::shown_model(model));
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

/// A whole `taskvoice ask` answer: under a header when `env` has colour, its lines as
/// [`render_answer_line_in`] draws them.
pub fn render_markdown_answer(markdown: &str, scope: &str, env: RenderEnv) -> String {
    let mut out = Vec::new();
    if env.color {
        out.extend([render_answer_header(scope, env), String::new()]);
    }
    let mut state = MarkdownBlockState::default();
    for line in markdown.trim().lines() {
        out.extend(render_answer_line_in(line, &mut state, env));
    }
    out.join("\n")
}

/// The first row of an answer on a terminal: `◆ Answer  [scope]`.
pub fn render_answer_header(scope: &str, env: RenderEnv) -> String {
    view_title(("Answer", style::cyan), scope, &[], env.width, env.color)
}

/// A spoken question as speech-to-text understood it, whole, to stay above its answer.
pub(crate) fn render_spoken_question(question: &str, env: RenderEnv) -> Vec<String> {
    let text = sanitize_display_text(question.trim());
    let lead = format!("  {} ", style::dim(env.color, "?"));
    let runs = [Run::words(&text, style::muted).gap(0)];
    flow(&lead, &runs, 4, env.width, env.color)
}
