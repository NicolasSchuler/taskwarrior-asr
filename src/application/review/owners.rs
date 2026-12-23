//! Whose a meeting's task is: the summary starts a task clearly given to someone with their name
//! in brackets, `[Ana] Regenerate the figures`. With `meeting.my_name` set, tasks of other people
//! begin skipped in Review and are left out with `--yes`.

use super::cards::ReviewCard;
use crate::domain::StructuredItem;

/// Prefixes that mean everyone in the meeting, so also the user.
const EVERYONE: [&str; 5] = ["all", "everyone", "everybody", "team", "we"];

/// The other people `item` belongs to (`Ana`, or `Ana, Ben`), or `None` when it is the user's
/// own, nobody's or everyone's.
pub(crate) fn other_owner<'a>(item: &'a StructuredItem, my_name: &str) -> Option<&'a str> {
    if !item.kind.creates_task() {
        return None;
    }
    let (owner, text) = item
        .description
        .trim_start()
        .strip_prefix('[')?
        .split_once(']')?;
    let owner = owner.trim();
    let names: Vec<&str> = owner
        .split([',', '&', '/', '+'])
        .flat_map(|part| part.split(" and "))
        .flat_map(|part| part.split(" und "))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    let mine = names
        .iter()
        .any(|name| same_person(name, my_name) || EVERYONE.contains(&name.to_lowercase().as_str()));
    // A bracket without a letter, such as `[1]` or `[ ]`, names nobody.
    let named = owner.chars().any(char::is_alphabetic) && !is_speaker_label(owner);
    (named && !mine && !text.trim().is_empty()).then_some(owner)
}

/// `Nicolas` and `Nicolas Schuler` are one person: one name holds every word of the other.
fn same_person(a: &str, b: &str) -> bool {
    let words = |name: &str| -> Vec<String> {
        name.split(|c: char| !c.is_alphanumeric() && c != '-')
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    let within = |few: &[String], many: &[String]| few.iter().all(|word| many.contains(word));
    !a.is_empty() && !b.is_empty() && (within(&a, &b) || within(&b, &a))
}

/// `Speaker 1`: a label nobody put a name to, which could be the user.
fn is_speaker_label(owner: &str) -> bool {
    owner
        .to_lowercase()
        .strip_prefix("speaker")
        .is_some_and(|rest| rest.trim().chars().all(|c| c.is_ascii_digit()))
}

/// Begin the cards of other people's tasks as skipped. Returns whether there are any.
pub(super) fn skip_others(cards: &mut [ReviewCard], my_name: Option<&str>) -> bool {
    let Some(my_name) = my_name else {
        return false;
    };
    let mut any = false;
    for card in cards {
        if other_owner(&card.item, my_name).is_some() {
            card.skipped = true;
            any = true;
        }
    }
    any
}

/// What Review says when [`skip_others`] skipped a task; `how` brings one back.
pub(super) fn others_skipped_notice(my_name: Option<&str>, how: &str) -> String {
    let name = my_name.unwrap_or("you");
    format!("Tasks for people other than {name} start skipped: {how}")
}

/// Take other people's tasks out of `items`, for `--yes`, where nobody can bring one back.
pub(super) fn split_others(
    items: Vec<StructuredItem>,
    my_name: Option<&str>,
) -> (Vec<StructuredItem>, Vec<StructuredItem>) {
    items
        .into_iter()
        .partition(|item| my_name.is_none_or(|me| other_owner(item, me).is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ItemKind;

    fn item(description: &str) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn only_a_task_named_for_someone_else_belongs_to_them() {
        let owner = |text: &str| other_owner(&item(text), "Nicolas Schuler").map(str::to_string);
        assert_eq!(
            owner("[Ana] Regenerate the figures").as_deref(),
            Some("Ana")
        );
        assert_eq!(
            owner("[Ana, Ben] Check the split").as_deref(),
            Some("Ana, Ben")
        );
        // The user, by any part of the name or among others.
        assert_eq!(owner("[Nicolas] Send the draft"), None);
        assert_eq!(owner("[nicolas schuler] Send the draft"), None);
        assert_eq!(owner("[Ana and Nicolas] Send the draft"), None);
        // Everyone, nobody, and a voice without a name.
        assert_eq!(owner("[Team] Read the reviews"), None);
        assert_eq!(owner("Send the draft"), None);
        assert_eq!(owner("[Speaker 2] Send the draft"), None);
        assert_eq!(owner("[1] Send the draft"), None);
        // A shared part of a word is no shared name.
        assert_eq!(owner("[Nico] Send the draft").as_deref(), Some("Nico"));
        // Changes to the user's own tasks stay, whoever they mention.
        let mut change = item("[Ana] wants this on Friday");
        change.kind = ItemKind::Annotate;
        assert_eq!(other_owner(&change, "Nicolas"), None);
    }
}
