//! Whose a meeting's task is: the summary starts a task clearly given to someone with their name
//! in brackets, `[Ana] Regenerate the figures`. With `meeting.my_name` set, tasks of other people
//! begin skipped in Review and are left out with `--yes`.

use super::cards::ReviewCard;
use crate::domain::{ItemKind, StructuredItem};

/// Prefixes that mean everyone in the meeting, so also the user.
const EVERYONE: [&str; 5] = ["all", "everyone", "everybody", "team", "we"];

/// The other people `item` belongs to (`Ana`, or `Ana, Ben`), or `None` when it is the user's
/// own, nobody's or everyone's.
pub(crate) fn other_owner<'a>(item: &'a StructuredItem, my_name: &str) -> Option<&'a str> {
    if item.kind != ItemKind::Todo || my_name.trim().is_empty() {
        return None;
    }
    let (owner, text) = item
        .description
        .trim_start()
        .strip_prefix('[')?
        .split_once(']')?;
    let owner = owner.trim();
    let names = split_owners(owner);
    let mine = names.iter().any(|name| {
        same_person(name, my_name)
            || is_speaker_label(name)
            || EVERYONE.contains(&name.to_lowercase().as_str())
    });
    // A bracket without a letter, such as `[1]` or `[ ]`, names nobody.
    let named = owner.chars().any(char::is_alphabetic) && !names.is_empty();
    (named && !mine && !text.trim().is_empty()).then_some(owner)
}

/// Split a bracketed owner list (`Ana, Ben`, `Ana AND Nicolas`, `Ana; Ben`) into individual names.
fn split_owners(owner: &str) -> Vec<String> {
    let mut names = Vec::new();
    for chunk in owner.split([',', '&', '/', '+', ';']) {
        let mut current = Vec::new();
        for word in chunk.split_whitespace() {
            if word.eq_ignore_ascii_case("and") || word.eq_ignore_ascii_case("und") {
                if !current.is_empty() {
                    names.push(std::mem::take(&mut current).join(" "));
                }
            } else {
                current.push(word);
            }
        }
        if !current.is_empty() {
            names.push(current.join(" "));
        }
    }
    names
}

/// `Nicolas` and `Nicolas Schuler` are one person: one name holds every word of the other, or
/// matches with initials (`Nicolas S.`, `N. Schuler`, `NS`).
fn same_person(a: &str, b: &str) -> bool {
    let words = |name: &str| -> Vec<String> {
        name.split(|c: char| !c.is_alphanumeric() && c != '-')
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let within = |few: &[String], many: &[String]| few.iter().all(|word| many.contains(word));
    if within(&a, &b) || within(&b, &a) {
        return true;
    }
    matches_with_initials(&a, &b) || matches_with_initials(&b, &a)
}

/// Whether `short` names the same person as `full` using initials: either concatenated initials
/// (`["ns"]` for `["nicolas", "schuler"]`) or at least one full word plus single-letter initials
/// matching distinct remaining words (`["nicolas", "s"]` or `["n", "schuler"]`).
fn matches_with_initials(short: &[String], full: &[String]) -> bool {
    if full.len() < 2 {
        return false;
    }
    if short.len() == 1 && short[0].chars().count() == full.len() {
        let initials: String = full.iter().filter_map(|w| w.chars().next()).collect();
        if short[0] == initials {
            return true;
        }
    }
    if short.len() > full.len() {
        return false;
    }
    let mut used = vec![false; full.len()];
    let mut full_word_matches = 0usize;
    let mut single_initials = Vec::new();
    for token in short {
        if let Some(pos) = full
            .iter()
            .enumerate()
            .position(|(i, w)| !used[i] && w == token)
        {
            used[pos] = true;
            full_word_matches += 1;
        } else if token.chars().count() == 1 {
            single_initials.push(token.chars().next().unwrap());
        } else {
            return false;
        }
    }
    if full_word_matches == 0 || single_initials.is_empty() {
        return false;
    }
    for initial in single_initials {
        let Some(pos) = full
            .iter()
            .enumerate()
            .position(|(i, w)| !used[i] && w.starts_with(initial))
        else {
            return false;
        };
        used[pos] = true;
    }
    true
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
    let Some(my_name) = my_name.map(str::trim).filter(|name| !name.is_empty()) else {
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
    let name = my_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("you");
    format!("Tasks for people other than {name} start skipped: {how}")
}

/// Take other people's tasks out of `items`, for `--yes`, where nobody can bring one back.
pub(super) fn split_others(
    items: Vec<StructuredItem>,
    my_name: Option<&str>,
) -> (Vec<StructuredItem>, Vec<StructuredItem>) {
    let my_name = my_name.map(str::trim).filter(|name| !name.is_empty());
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
        // Findings use `[Topic]` prefixes, never task owners.
        let mut finding = item("[Perf] Cache hit rate dropped");
        finding.kind = ItemKind::Finding;
        assert_eq!(other_owner(&finding, "Nicolas Schuler"), None);
        // Case-insensitive connectors, semicolons, initials, and mixed speaker labels.
        assert_eq!(owner("[Ana AND Nicolas] Send the draft"), None);
        assert_eq!(owner("[Ana und Nicolas] Send the draft"), None);
        assert_eq!(owner("[Ana; Nicolas] Send the draft"), None);
        assert_eq!(owner("[Nicolas S.] Send the draft"), None);
        assert_eq!(owner("[N. Schuler] Send the draft"), None);
        assert_eq!(owner("[NS] Send the draft"), None);
        assert_eq!(owner("[Speaker 1, Ana] Send the draft"), None);
        // Blank `my_name` skips nothing.
        assert_eq!(other_owner(&item("[Ana] Check"), "   "), None);
        let (mine, others) = split_others(vec![item("[Ana] Check")], Some("   "));
        assert_eq!(mine.len(), 1);
        assert!(others.is_empty());
        assert_eq!(
            others_skipped_notice(Some("   "), "[Space] brings one back."),
            "Tasks for people other than you start skipped: [Space] brings one back."
        );
    }
}
