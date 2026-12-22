//! The line above Review's keys that says what a commit saves: how many items, and whether the
//! transcript goes with the new tasks, and why not.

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

/// What a commit would save.
#[derive(Debug, Clone, Copy)]
pub(super) struct Saving {
    pub(super) total: usize,
    pub(super) kept: usize,
    pub(super) transcript: TranscriptFate,
}

impl Saving {
    /// `Saves 2 of 3 items. The transcript is left off because an item is skipped.`
    pub(super) fn line(self) -> String {
        let count = if self.kept == self.total {
            format!("Saves {}.", count_noun(self.kept, "item", "items"))
        } else {
            format!("Saves {} of {} items.", self.kept, self.total)
        };
        let transcript = match self.transcript {
            TranscriptFate::Silent => return count,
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
        format!("{count} {transcript}")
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
    }
}
