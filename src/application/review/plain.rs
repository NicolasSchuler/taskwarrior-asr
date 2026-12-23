//! Review as lines of text (`--plain`, or `ui.plain`, on a terminal): the items with the same
//! labels and dates as the cards, what would be saved, then `Save 3 items? [Y/n/e]` on stderr.
//! Enter saves everything; `e` walks through the items one by one (keep, skip or
//! change each field), then asks again.

use super::cards::{ReviewCard, canonical};
use super::fields::{field_hint, field_input};
use super::owners::{others_skipped_notice, skip_others};
use super::summary::{ClipboardFate, Saving, TranscriptFate};
use super::{ReviewDecision, ReviewRequest, effective_review_commit_opts, left_out_lines};
use crate::capture_commit::CaptureReview;
use crate::domain::{CommitOptions, ItemKind, StructuredItem};
use crate::planning::plan_batch;
use crate::ui::input::read_prompt_line;
use crate::ui::views::{CardField, RenderEnv, plain_item_line};
use crate::ui::{count_noun, sanitize_display_text, wrap_for_stderr};
use std::io::{self, Write};

/// One line on stderr, broken between words on a terminal.
fn say(line: &str) {
    eprintln!("{}", wrap_for_stderr(line, 0));
}

/// An answer to one of the prompts.
enum Answer {
    /// Enter alone.
    Default,
    /// Anything else, trimmed.
    Text(String),
    /// End of input, or the command is ending: nothing is committed.
    Closed,
}

fn ask(prompt: &str) -> anyhow::Result<Answer> {
    eprint!("{}", wrap_for_stderr(prompt, 0));
    let _ = io::stderr().flush();
    let line = read_prompt_line()?;
    if line.is_empty() {
        return Ok(Answer::Closed);
    }
    Ok(match line.trim() {
        "" => Answer::Default,
        text => Answer::Text(text.to_string()),
    })
}

fn is_one_of(text: &str, words: &[&str]) -> bool {
    words.contains(&text.to_ascii_lowercase().as_str())
}

pub(super) fn confirm_plain_commit(
    items: Vec<StructuredItem>,
    request: &ReviewRequest<'_>,
) -> anyhow::Result<ReviewDecision> {
    if let Some(w) = request.combined_warning {
        say(&format!("warning: {}", sanitize_display_text(w)));
    }
    if let Some(fix) = request.fallback_advice() {
        eprintln!("  {}", wrap_for_stderr(&fix, 2));
    }
    if let Some(source) = request.extras.proposed_from {
        say(&format!("Proposed from: {}", sanitize_display_text(source)));
    }
    if let Some(clipboard) = request.extras.clipboard {
        say(&format!("Clipboard: {}", sanitize_display_text(clipboard)));
    }
    let env = RenderEnv::stderr(request.ui);
    let mut cards = ReviewCard::deal(items, &[], request.open_tasks, request.recent_findings);
    if skip_others(&mut cards, request.extras.my_name) {
        say(&sanitize_display_text(&others_skipped_notice(
            request.extras.my_name,
            "answer e to bring one back.",
        )));
    }
    for line in left_out_lines(request.extras.left_out) {
        say(&sanitize_display_text(&line));
    }
    loop {
        let opts = effective_review_commit_opts(
            request.commit_opts,
            cards.iter().map(|card| &card.item),
            cards.iter().any(|card| card.skipped),
            request.open_tasks,
            false,
        );
        let kept: Vec<StructuredItem> = cards
            .iter()
            .filter(|card| !card.skipped)
            .map(|card| card.item.clone())
            .collect();
        let plan = plan_batch(&kept, &opts)?;
        print_items(&cards, &opts, env);
        if kept.is_empty() {
            say("All items are skipped: answer e to bring one back, or n to leave.");
        } else {
            let saving = Saving {
                kept: kept.len(),
                transcript: TranscriptFate::of(
                    &plan,
                    request.commit_opts,
                    request.transcript_preview,
                    cards.iter().any(|card| card.skipped),
                ),
                clipboard: ClipboardFate::of(&plan, request.extras.clipboard),
            };
            if let Some(line) = saving.line() {
                say(&line);
            }
        }
        let commit = match ask_to_save(kept.len())? {
            SaveAnswer::Save => true,
            SaveAnswer::GoThrough => {
                if !walk(&mut cards, &opts, request)? {
                    return Ok(ReviewDecision::Cancel);
                }
                false
            }
            SaveAnswer::Leave => return Ok(ReviewDecision::Cancel),
        };
        if commit && !kept.is_empty() {
            return Ok(ReviewDecision::Commit {
                items: plan.items,
                transcript: plan.options.raw_transcript,
                review: CaptureReview::Confirmed,
            });
        }
    }
}

/// The answer to the question whether to save the items.
enum SaveAnswer {
    Save,
    /// Keep, skip or change each item, then ask again.
    GoThrough,
    Leave,
}

/// `Save 3 items? [Y/n/e]`, saying what each answer does; anything else is asked again, since a
/// slip must not throw the words away. When every item is skipped, only `e` and `n` apply.
fn ask_to_save(kept: usize) -> anyhow::Result<SaveAnswer> {
    if kept == 0 {
        let prompt = "No items selected. [e] go through them, [n] save nothing: ";
        loop {
            match ask(prompt)? {
                Answer::Closed => return Ok(SaveAnswer::Leave),
                Answer::Text(text) if is_one_of(&text, &["n", "no", "q"]) => {
                    return Ok(SaveAnswer::Leave);
                }
                Answer::Default => return Ok(SaveAnswer::GoThrough),
                Answer::Text(text) if is_one_of(&text, &["e", "edit"]) => {
                    return Ok(SaveAnswer::GoThrough);
                }
                Answer::Text(_) => eprintln!("Answer e or n."),
            }
        }
    }
    let prompt = format!(
        "Save {}? [Y/n/e] (y = yes, n = save nothing, e = go through them): ",
        count_noun(kept, "item", "items")
    );
    loop {
        match ask(&prompt)? {
            Answer::Default => return Ok(SaveAnswer::Save),
            Answer::Closed => return Ok(SaveAnswer::Leave),
            Answer::Text(text) if is_one_of(&text, &["y", "yes"]) => return Ok(SaveAnswer::Save),
            Answer::Text(text) if is_one_of(&text, &["n", "no", "q"]) => {
                return Ok(SaveAnswer::Leave);
            }
            Answer::Text(text) if is_one_of(&text, &["e", "edit"]) => {
                return Ok(SaveAnswer::GoThrough);
            }
            Answer::Text(_) => eprintln!("Answer y, n or e."),
        }
    }
}

/// The numbered items, as on the cards.
fn print_items(cards: &[ReviewCard], opts: &CommitOptions, env: RenderEnv) {
    eprintln!("Proposed {}:", count_noun(cards.len(), "item", "items"));
    for (at, card) in cards.iter().enumerate() {
        for line in card_lines(at, card, opts, env) {
            eprintln!("{line}");
        }
    }
}

/// Card `at` as numbered text: the item as on its card, then its similar-task hint.
pub(super) fn card_lines(
    at: usize,
    card: &ReviewCard,
    opts: &CommitOptions,
    env: RenderEnv,
) -> Vec<String> {
    let original = card.comparable_original(opts);
    let item = canonical(&card.item, opts).unwrap_or_else(|| card.item.clone());
    let line = plain_item_line(
        &item,
        card.target.as_ref(),
        original.as_ref(),
        opts,
        env.now,
    );
    let skipped = if card.skipped { "(skipped) " } else { "" };
    let mut lines = vec![env.hanging(&format!("  {}. ", at + 1), &format!("{skipped}{line}"))];
    if let Some(hint) = card.hint.as_deref().filter(|_| !card.skipped) {
        lines.push(env.hanging("     ", hint));
    }
    lines
}

/// Ask about each item in turn: keep it, skip it, or change its fields. `false` when the input
/// closed.
fn walk(
    cards: &mut [ReviewCard],
    opts: &CommitOptions,
    request: &ReviewRequest<'_>,
) -> anyhow::Result<bool> {
    let total = cards.len();
    let env = RenderEnv::stderr(request.ui);
    for (at, card) in cards.iter_mut().enumerate() {
        let line = plain_item_line(&card.item, card.target.as_ref(), None, opts, env.now);
        let skipped = if card.skipped { "(skipped) " } else { "" };
        eprintln!(
            "{}",
            env.hanging(&format!("{}/{total} ", at + 1), &format!("{skipped}{line}"))
        );
        let prompt = if card.skipped {
            "Keep it? [y/N/e] (y = bring it back, n = keep skipped, e = change it): "
        } else {
            "Keep it? [Y/n/e] (n = skip it, e = change it): "
        };
        let default = if card.skipped { "n" } else { "y" };
        loop {
            let answer = match ask(prompt)? {
                Answer::Closed => return Ok(false),
                Answer::Default => default.to_string(),
                Answer::Text(text) => text.to_ascii_lowercase(),
            };
            match answer.as_str() {
                "y" | "yes" => card.skipped = false,
                "n" | "no" => card.skipped = true,
                "e" | "edit" => {
                    card.skipped = false;
                    if !change_fields(&mut card.item, opts, request)? {
                        return Ok(false);
                    }
                }
                _ => {
                    eprintln!("Answer y to keep it, n to skip it or e to change it.");
                    continue;
                }
            }
            break;
        }
    }
    Ok(true)
}

/// Ask for each field the item's kind uses, showing its value; Enter keeps it. A value that does
/// not fit is refused with the reason and asked for again.
fn change_fields(
    item: &mut StructuredItem,
    opts: &CommitOptions,
    request: &ReviewRequest<'_>,
) -> anyhow::Result<bool> {
    let default_due_time = &request.cfg.behavior.default_due_time;
    let env = RenderEnv::stderr(request.ui);
    eprintln!("  Enter keeps a value as shown; - clears it.");
    let mut draft = item.clone();
    loop {
        for field in CardField::offered(draft.kind) {
            let label = field.label(draft.kind);
            // What may be typed; what an empty field means is said above.
            let hint = field_hint(field, draft.kind, opts);
            if let Some(forms) = hint.split(" · ").next().filter(|forms| !forms.is_empty()) {
                eprintln!("{}", env.hanging("  ", &format!("{label}: {forms}")));
            }
            loop {
                let current = match field_input(field, &draft, default_due_time) {
                    typed if typed.is_empty() => unset_label(field, &draft, opts),
                    typed => sanitize_display_text(&typed),
                };
                let typed = match ask(&format!("  {label} [{current}]: "))? {
                    Answer::Closed => return Ok(false),
                    Answer::Default => break,
                    // `-` clears a note or a new title, as it clears the other fields.
                    Answer::Text(text) if field == CardField::Text && text == "-" => String::new(),
                    Answer::Text(text) => text,
                };
                match super::fields::set_field_only(field, &mut draft, &typed, default_due_time) {
                    Ok(()) => break,
                    Err(error) => {
                        eprintln!("{}", env.hanging("  ", &sanitize_display_text(&error)))
                    }
                }
            }
        }
        match super::fields::validate_item(&draft, opts) {
            Ok(()) => {
                *item = draft;
                return Ok(true);
            }
            Err(error) => eprintln!("{}", env.hanging("  ", &sanitize_display_text(&error))),
        }
    }
}

/// What an empty field stands for, in the prompt: the repository's project, `unchanged` for a
/// change to an existing task, else `none`.
fn unset_label(field: CardField, item: &StructuredItem, opts: &CommitOptions) -> String {
    if item.kind == ItemKind::Update {
        return "unchanged".to_string();
    }
    match (field, opts.default_project.as_deref()) {
        (CardField::Project, Some(project)) => {
            format!("{}, this repository", sanitize_display_text(project))
        }
        _ => "none".to_string(),
    }
}
