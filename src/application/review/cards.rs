//! Review's cards: one per proposed item, with what Review knows about it (target, skip, the
//! open task it looks like) and the changes made to it, which survive edits elsewhere and the
//! round trip through the editor.

use super::super::workspace::resolve_review_targets;
use crate::domain::{CommitOptions, StructuredItem, TwTask};
use crate::planning::plan_batch;
use crate::text::tokenize_lower;
use crate::ui::sanitize_display_text;
use crate::ui::views::{CardView, ReviewTargetInfo};
use std::collections::HashSet;

/// How many logged findings Review compares new items against: the most recently completed.
pub(in crate::application) const RELATED_HINT_FINDINGS: usize = 50;

/// What Review compares new items against: every open task, and the
/// [`RELATED_HINT_FINDINGS`] most recently completed of `findings` (in any order).
pub(in crate::application) fn related_hint_candidates<'a>(
    open_tasks: &'a [TwTask],
    findings: &'a [TwTask],
) -> Vec<&'a TwTask> {
    let mut newest: Vec<&TwTask> = findings.iter().collect();
    newest.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
    newest.truncate(RELATED_HINT_FINDINGS);
    open_tasks.iter().chain(newest).collect()
}

/// The open task or recent finding a new item looks like, from word overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelatedTask {
    pub(crate) id: Option<u64>,
    pub(crate) description: String,
    /// An open task, rather than a logged finding.
    pub(crate) open: bool,
}

impl RelatedTask {
    fn of(task: &TwTask) -> Self {
        Self {
            id: task.id.filter(|&id| id > 0),
            description: task.description.clone(),
            open: task.status != "completed",
        }
    }

    /// The card's hint: `similar to open #12: "Rerun the baseline"`.
    pub(crate) fn hint(&self) -> String {
        let prefix = if !self.open {
            "logged finding".to_string()
        } else if let Some(id) = self.id {
            format!("open #{id}")
        } else {
            "open task".to_string()
        };
        let snippet = sanitize_display_text(&self.description);
        let short = if snippet.chars().count() > 54 {
            format!("{}…", snippet.chars().take(54).collect::<String>())
        } else {
            snippet
        };
        format!("similar to {prefix}: \"{short}\"")
    }
}

/// For each item, the open task or recent finding it looks most like (todos and findings only),
/// computed locally from word overlap; no Taskwarrior or LLM call.
pub(in crate::application) fn related_tasks(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<Option<RelatedTask>> {
    let mut best: Vec<Option<(f64, &TwTask)>> = vec![None; items.len()];
    let queries: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.kind.creates_task())
        .filter_map(|(index, item)| {
            let tokens: HashSet<_> = tokenize_lower(&item.description).into_iter().collect();
            (tokens.len() >= 2).then_some((index, tokens))
        })
        .collect();

    if !queries.is_empty() {
        for task in related_hint_candidates(open_tasks, recent_findings) {
            // tokenize_lower already returns distinct words. Reuse this list
            // across the entire capture, then release it before the next task.
            let words = tokenize_lower(&task.description);
            for (index, tokens) in &queries {
                let overlap = words.iter().filter(|word| tokens.contains(*word)).count();
                if overlap < 2 {
                    continue;
                }
                let union = tokens.len() + words.len() - overlap;
                let jaccard = overlap as f64 / union as f64;
                let containment = overlap as f64 / tokens.len().min(words.len()) as f64;
                let score = jaccard.max(containment * 0.75);
                if score >= 0.45 && best[*index].is_none_or(|(previous, _)| score > previous) {
                    best[*index] = Some((score, task));
                }
            }
        }
    }
    best.into_iter()
        .map(|winner| winner.map(|(_, task)| RelatedTask::of(task)))
        .collect()
}

/// One "similar to …" hint per item for the Review cards (see [`related_tasks`]).
#[cfg(test)]
pub(crate) fn compute_related_hints(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<Option<String>> {
    related_tasks(items, open_tasks, recent_findings)
        .into_iter()
        .map(|related| related.map(|task| task.hint()))
        .collect()
}

/// One proposed change in Review and what Review knows about it. Keeping these together, one card
/// per item, means a skip, a target or a hint can never end up next to another item when cards
/// are edited, reordered or dropped.
#[derive(Debug, Clone)]
pub(crate) struct ReviewCard {
    /// The change as it stands, with the edits made in Review.
    pub(crate) item: StructuredItem,
    /// The change as it was proposed (by the model, a saved capture or the editor), before any
    /// edit in Review. Fields that differ show `old → new`.
    pub(crate) original: StructuredItem,
    /// Left out of the commit.
    pub(crate) skipped: bool,
    /// The existing task the item acts on, when a commit would accept its target.
    pub(crate) target: Option<ReviewTargetInfo>,
    /// The target is not an open task in the reviewed workspace: the card must be skipped or
    /// edited before the batch can commit.
    pub(crate) unresolved: bool,
    /// "similar to …" for a new task that looks like an open task or a recent finding.
    pub(crate) hint: Option<String>,
}

impl ReviewCard {
    /// One card per item, in order, none skipped. `unresolved` lists the items whose target is
    /// not open in `open_tasks` (see `pin_resolvable_targets`); targets and hints are looked up
    /// locally, without Taskwarrior or a model.
    pub(crate) fn deal(
        items: Vec<StructuredItem>,
        unresolved: &[usize],
        open_tasks: &[TwTask],
        recent_findings: &[TwTask],
    ) -> Vec<Self> {
        let related = related_tasks(&items, open_tasks, recent_findings);
        let targets = resolve_review_targets(&items, open_tasks);
        items
            .into_iter()
            .zip(related)
            .zip(targets)
            .enumerate()
            .map(|(index, ((item, related), target))| Self {
                original: item.clone(),
                item,
                skipped: false,
                target,
                unresolved: unresolved.contains(&index),
                hint: related.as_ref().map(RelatedTask::hint),
            })
            .collect()
    }

    /// The original in the canonical form the cards compare against, when it is of the same
    /// kind as the item (`None` otherwise, or when it cannot be planned).
    pub(crate) fn comparable_original(&self, opts: &CommitOptions) -> Option<StructuredItem> {
        if self.original.kind != self.item.kind {
            return None;
        }
        canonical(&self.original, opts)
    }
}

/// `item` as planning puts it (normalized dates, projects and tags), or `None` when it is
/// invalid on its own.
pub(crate) fn canonical(item: &StructuredItem, opts: &CommitOptions) -> Option<StructuredItem> {
    let mut opts = opts.clone();
    opts.raw_transcript = None;
    plan_batch(std::slice::from_ref(item), &opts)
        .ok()
        .map(|plan| plan.items()[0].clone())
}

/// What a card hands the view for one frame, besides the card: its canonical original.
pub(crate) struct CardExtras {
    original: Option<StructuredItem>,
}

impl CardExtras {
    pub(crate) fn of(card: &ReviewCard, opts: &CommitOptions) -> Self {
        Self {
            original: card.comparable_original(opts),
        }
    }

    /// The card as the view draws it.
    pub(crate) fn view<'a>(&'a self, card: &'a ReviewCard) -> CardView<'a> {
        CardView {
            item: &card.item,
            skipped: card.skipped,
            target: card.target.as_ref(),
            unresolved: card.unresolved,
            hint: card.hint.as_deref(),
            original: self.original.as_ref(),
            merge_key: None,
            merge_note: None,
        }
    }
}

/// The cards after the editor returned `edited` (each with its `skip` mark from the draft): a
/// card whose item came back unchanged at the same place keeps everything Review knew about it
/// (its proposal and hint); a changed item at the same place, of the same kind and target,
/// keeps its proposal so the card still shows `old → new`; anything else is a new proposal. Every
/// target was pinned by the editor, so none is unresolved.
pub(crate) fn after_editor(
    before: &[ReviewCard],
    edited: Vec<(StructuredItem, bool)>,
    opts: &CommitOptions,
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<ReviewCard> {
    let items: Vec<StructuredItem> = edited.iter().map(|(item, _)| item.clone()).collect();
    let mut fresh = ReviewCard::deal(items, &[], open_tasks, recent_findings);
    for (at, (card, (item, skip))) in fresh.iter_mut().zip(edited).enumerate() {
        card.skipped = skip;
        let Some(old) = before.get(at) else {
            continue;
        };
        let old_item = canonical(&old.item, opts).unwrap_or_else(|| old.item.clone());
        let new_item = canonical(&item, opts).unwrap_or(item);
        if old_item == new_item {
            *card = ReviewCard {
                skipped: skip,
                item: old.item.clone(),
                ..old.clone()
            };
        } else if old.item.kind == new_item.kind && old.item.target == new_item.target {
            card.original = old.original.clone();
        }
    }
    fresh
}
