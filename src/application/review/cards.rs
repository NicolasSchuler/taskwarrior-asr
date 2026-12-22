//! Review's cards: one per proposed item, with what Review knows about it (target, skip, the
//! open task it looks like) and the changes made to it, which survive edits elsewhere and the
//! round trip through the editor.

use super::super::workspace::resolve_review_targets;
use crate::domain::{CommitOptions, ItemKind, StructuredItem, TwTask};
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
    pub(crate) uuid: String,
    pub(crate) id: Option<u64>,
    pub(crate) description: String,
    /// An open task, which a new item can be merged into; a logged finding cannot.
    pub(crate) open: bool,
}

impl RelatedTask {
    fn of(task: &TwTask) -> Self {
        Self {
            uuid: task.uuid.clone(),
            id: task.id.filter(|&id| id > 0),
            description: task.description.clone(),
            open: task.status != "completed",
        }
    }

    /// `#12`, or `the matching task` without a working ID.
    pub(crate) fn label(&self) -> String {
        self.id
            .map_or_else(|| "the matching task".to_string(), |id| format!("#{id}"))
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

/// What a new item that looks like an open task becomes (P5): a new task of its own, a note on
/// the open task, or a change to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Merge {
    #[default]
    Separate,
    Note,
    Update,
}

impl Merge {
    fn next(self) -> Self {
        match self {
            Self::Separate => Self::Note,
            Self::Note => Self::Update,
            Self::Update => Self::Separate,
        }
    }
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
    /// The task behind `hint`.
    pub(crate) related: Option<RelatedTask>,
    /// Whether the item was merged into `related`.
    pub(crate) merge: Merge,
    /// The new item as it was before it was merged, restored by keeping it separate again.
    separate: Option<StructuredItem>,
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
                related,
                merge: Merge::Separate,
                separate: None,
            })
            .collect()
    }

    /// The label of the `a` key on this card (`add to #12`), when its item looks like an open
    /// task and is new or merged into it.
    pub(crate) fn merge_key(&self) -> Option<String> {
        let related = self.related.as_ref().filter(|related| related.open)?;
        if self.merge == Merge::Separate && !self.item.kind.creates_task() {
            return None;
        }
        let label = related.label();
        Some(match self.merge.next() {
            Merge::Note => format!("add to {label}"),
            Merge::Update => format!("update {label} instead"),
            Merge::Separate => "keep separate".to_string(),
        })
    }

    /// The line a merged card shows.
    pub(crate) fn merge_note(&self) -> Option<String> {
        let related = self.related.as_ref()?;
        let label = related.label();
        match self.merge {
            Merge::Separate => None,
            Merge::Note => Some(format!("added to {label} as a note instead of a new task")),
            Merge::Update => Some(format!(
                "changes {label} instead of a new task: its title becomes the new one"
            )),
        }
    }

    /// Turn the item into the next of: a new task, a note on the open task it looks like, a
    /// change to that task (P5). The result is an ordinary item with a pinned target, so commit,
    /// receipt and undo treat it like any other.
    pub(crate) fn cycle_merge(&mut self) -> bool {
        let Some(related) = self.related.clone().filter(|related| related.open) else {
            return false;
        };
        if self.merge == Merge::Separate && !self.item.kind.creates_task() {
            return false;
        }
        let separate = match self.merge {
            Merge::Separate => self.item.clone(),
            Merge::Note | Merge::Update => {
                self.separate.clone().unwrap_or_else(|| self.item.clone())
            }
        };
        self.merge = self.merge.next();
        let target = || ReviewTargetInfo {
            id: related.id,
            description: related.description.clone(),
        };
        let pinned = Some(related.uuid.clone());
        match self.merge {
            Merge::Separate => {
                self.item = separate;
                self.separate = None;
                self.target = None;
            }
            Merge::Note => {
                self.item = StructuredItem {
                    kind: ItemKind::Annotate,
                    description: separate.description.clone(),
                    target: pinned,
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: Vec::new(),
                };
                self.separate = Some(separate);
                self.target = Some(target());
            }
            Merge::Update => {
                let schedule = separate.kind.accepts_schedule();
                self.item = StructuredItem {
                    kind: ItemKind::Update,
                    description: separate.description.clone(),
                    target: pinned,
                    project: None,
                    due: separate.due.clone().filter(|_| schedule),
                    wait: separate.wait.clone().filter(|_| schedule),
                    priority: separate.priority.filter(|_| schedule),
                    tags: separate.tags.clone(),
                };
                self.separate = Some(separate);
                self.target = Some(target());
            }
        }
        self.unresolved = false;
        true
    }

    /// The original in the canonical form the cards compare against, when it is of the same
    /// kind as the item (`None` otherwise, or when it cannot be planned).
    pub(crate) fn comparable_original(&self, opts: &CommitOptions) -> Option<StructuredItem> {
        if self.original.kind != self.item.kind || self.merge != Merge::Separate {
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

/// What a card hands the view for one frame, besides the card: its canonical original and the
/// `a` key and merge texts.
pub(crate) struct CardExtras {
    original: Option<StructuredItem>,
    merge_key: Option<String>,
    merge_note: Option<String>,
}

impl CardExtras {
    pub(crate) fn of(card: &ReviewCard, opts: &CommitOptions) -> Self {
        Self {
            original: card.comparable_original(opts),
            merge_key: card.merge_key(),
            merge_note: card.merge_note(),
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
            merge_key: self.merge_key.as_deref(),
            merge_note: self.merge_note.as_deref(),
        }
    }
}

/// The cards after the editor returned `edited` (each with its `skip` mark from the draft): a
/// card whose item came back unchanged at the same place keeps everything Review knew about it
/// (its proposal, merge and hint); a changed item at the same place, of the same kind and target,
/// keeps its proposal so the card still shows `old → new`; anything else is a new proposal.
/// `unresolved` lists the items whose target is not open (only a skipped item may keep one).
pub(crate) fn after_editor(
    before: &[ReviewCard],
    edited: Vec<(StructuredItem, bool)>,
    unresolved: &[usize],
    opts: &CommitOptions,
    (open_tasks, recent_findings): (&[TwTask], &[TwTask]),
) -> Vec<ReviewCard> {
    let items: Vec<StructuredItem> = edited.iter().map(|(item, _)| item.clone()).collect();
    let mut fresh = ReviewCard::deal(items, unresolved, open_tasks, recent_findings);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Priority;
    use serde_json::json;

    fn tasks(value: serde_json::Value) -> Vec<TwTask> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn merging_cycles_through_note_update_and_back_to_the_same_new_item() {
        let open = tasks(
            json!([{"uuid":"8045d1d7-aaaa-4bbb-8ccc-dddddddddddd", "id":3,
            "status":"pending", "description":"Rerun the baseline on the new data split"}]),
        );
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: "Rerun the baseline with seed 42".into(),
            target: None,
            project: Some("paper".into()),
            due: Some("2026-12-28".into()),
            wait: None,
            priority: Some(Priority::H),
            tags: vec!["eval".into()],
        };
        let mut card = ReviewCard::deal(vec![item.clone()], &[], &open, &[]).remove(0);
        assert_eq!(card.merge_key().as_deref(), Some("add to #3"));

        assert!(card.cycle_merge());
        assert_eq!(card.item.kind, ItemKind::Annotate);
        assert_eq!(card.item.target.as_deref(), Some(open[0].uuid.as_str()));
        assert_eq!(card.item.description, item.description);
        assert_eq!(card.item.due, None);
        assert_eq!(card.target.as_ref().and_then(|t| t.id), Some(3));
        assert_eq!(card.merge_key().as_deref(), Some("update #3 instead"));

        assert!(card.cycle_merge());
        assert_eq!(card.item.kind, ItemKind::Update);
        assert_eq!(card.item.priority, Some(Priority::H));
        assert_eq!(
            card.item.project, None,
            "an update keeps the task's project"
        );
        assert_eq!(card.merge_key().as_deref(), Some("keep separate"));

        assert!(card.cycle_merge());
        assert_eq!(card.item, item);
        assert_eq!(card.target, None);
        assert_eq!(card.merge, Merge::Separate);
    }

    #[test]
    fn a_logged_finding_or_a_change_to_a_task_offers_no_merge() {
        let findings = tasks(json!([{"uuid":"99990000-1111-4222-8333-444444444444",
            "status":"completed", "end":"20261201T120000Z",
            "description":"Rerun the baseline on the new data split"}]));
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: "Rerun the baseline with seed 42".into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
        };
        let mut card = ReviewCard::deal(vec![item], &[], &[], &findings).remove(0);
        assert!(card.hint.is_some());
        assert_eq!(card.merge_key(), None);
        assert!(!card.cycle_merge());
    }
}
