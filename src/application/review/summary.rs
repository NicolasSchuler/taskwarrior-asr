//! The line above Review's keys that says what a commit saves: how many items, and whether the
//! transcript and the clipboard text go with the new tasks, and why not.

use crate::domain::CommitOptions;
use crate::planning::BatchPlan;
use crate::ui::count_noun;

/// What happens to the transcript on commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TranscriptFate {
    /// Nothing to say: no transcript, or no new task to attach it to.
    Silent,
    /// Attached to each new task.
    Attached,
    /// `behavior.annotate_transcript` is off.
    SettingOff,
    /// Left off because an item was skipped: the whole transcript would carry the skipped item's
    /// words onto the others.
    Skipped,
    /// Left off because the items go to different projects.
    Projects,
}

impl TranscriptFate {
    /// What committing `plan` does with `transcript`. `base` holds the options before Review (so
    /// whether the setting attaches a transcript at all); `skipped` says a skipped item is the
    /// reason it was left off.
    pub(super) fn of(
        plan: &BatchPlan,
        base: &CommitOptions,
        transcript: Option<&str>,
        skipped: bool,
    ) -> Self {
        let new_tasks = plan.items().iter().any(|item| item.kind.creates_task());
        let has_transcript = transcript.is_some_and(|text| !text.trim().is_empty());
        if !new_tasks || !has_transcript {
            Self::Silent
        } else if plan.options().raw_transcript.is_some() {
            Self::Attached
        } else if base.raw_transcript.is_none() {
            Self::SettingOff
        } else if skipped {
            Self::Skipped
        } else {
            Self::Projects
        }
    }
}

/// Whether the `--clipboard` text goes with the new tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClipboardFate {
    /// No `--clipboard`.
    Absent,
    /// Attached to each new task.
    Attached,
    /// No item creates a task to attach it to.
    NoNewTask,
}

impl ClipboardFate {
    pub(super) fn of(plan: &BatchPlan, clipboard: Option<&str>) -> Self {
        if clipboard.is_none() {
            Self::Absent
        } else if plan.items().iter().any(|item| item.kind.creates_task()) {
            Self::Attached
        } else {
            Self::NoNewTask
        }
    }
}

/// What a commit would save.
#[derive(Debug, Clone, Copy)]
pub(super) struct Saving {
    pub(super) total: usize,
    pub(super) kept: usize,
    pub(super) transcript: TranscriptFate,
    pub(super) clipboard: ClipboardFate,
}

impl Saving {
    /// `Saves 2 of 3 items. The transcript is left off because an item is skipped.`
    pub(super) fn line(self) -> String {
        self.sentence("Saves")
    }

    /// The same for a dry run, which saves nothing: `A commit would save 2 items. …`
    pub(super) fn would_line(self) -> String {
        self.sentence("A commit would save")
    }

    fn sentence(self, verb: &str) -> String {
        let count = if self.kept == self.total {
            format!("{verb} {}.", count_noun(self.kept, "item", "items"))
        } else {
            format!("{verb} {} of {} items.", self.kept, self.total)
        };
        if self.transcript == TranscriptFate::Attached && self.clipboard == ClipboardFate::Attached
        {
            return format!(
                "{count} The transcript and the clipboard text are attached to each new task."
            );
        }
        let transcript = match self.transcript {
            TranscriptFate::Silent => "",
            TranscriptFate::Attached => "The transcript is attached to each new task.",
            TranscriptFate::SettingOff => {
                "The transcript is not attached (behavior.annotate_transcript is off)."
            }
            TranscriptFate::Skipped => {
                "The transcript is left off because an item is skipped (it may mention it)."
            }
            TranscriptFate::Projects => {
                "The transcript is left off because the items go to different projects."
            }
        };
        let clipboard = match self.clipboard {
            ClipboardFate::Absent => "",
            ClipboardFate::Attached => "The clipboard text is attached to each new task.",
            ClipboardFate::NoNewTask => {
                "The clipboard text is not attached: no item is a new task."
            }
        };
        [count.as_str(), transcript, clipboard]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_count_and_why_the_transcript_is_left_off() {
        let saving = |kept, transcript| Saving {
            total: 3,
            kept,
            transcript,
            clipboard: ClipboardFate::Absent,
        };
        assert_eq!(saving(3, TranscriptFate::Silent).line(), "Saves 3 items.");
        assert_eq!(
            saving(2, TranscriptFate::Skipped).line(),
            "Saves 2 of 3 items. The transcript is left off because an item is skipped (it may \
             mention it)."
        );
        assert!(
            saving(3, TranscriptFate::Attached)
                .line()
                .ends_with("attached to each new task.")
        );
        let with_clipboard = |clipboard| Saving {
            clipboard,
            ..saving(3, TranscriptFate::Silent)
        };
        assert_eq!(
            with_clipboard(ClipboardFate::Attached).would_line(),
            "A commit would save 3 items. The clipboard text is attached to each new task."
        );
        assert_eq!(
            with_clipboard(ClipboardFate::NoNewTask).line(),
            "Saves 3 items. The clipboard text is not attached: no item is a new task."
        );
        assert_eq!(
            Saving {
                clipboard: ClipboardFate::Attached,
                ..saving(3, TranscriptFate::Attached)
            }
            .line(),
            "Saves 3 items. The transcript and the clipboard text are attached to each new task."
        );
    }
}
