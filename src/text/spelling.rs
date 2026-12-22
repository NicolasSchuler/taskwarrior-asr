//! Noticing a corrected spelling: which words a user's edit turned into a name or technical
//! term, so Review can offer to remember it (see `crate::spellings`).

use super::is_function_word;

/// A word or short phrase the user replaced with a spelling worth remembering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Correction {
    /// What the text said before the edit, e.g. `Laura`.
    pub heard: String,
    /// What the user wrote instead, e.g. `LoRA`.
    pub spelling: String,
}

/// Longest run of words, on either side of a replacement, that still counts as one correction.
const MAX_WORDS: usize = 3;
/// Longer texts are not compared word by word (the alignment is quadratic).
const MAX_TEXT_WORDS: usize = 400;

/// The corrections in an edit from `before` to `after`: each place where up to three words were
/// replaced by up to three others that sound alike (the same letters ignoring case and spaces,
/// or close by edit distance) and the new text looks like a name or technical term (it has a
/// capital letter or digit that the old one lacked in that place). `Laura` -> `LoRA`,
/// `flash attention` -> `FlashAttention` and `pie torch` -> `PyTorch` count; rewording,
/// changed dates and numbers, plain lowercase words and a capital at the start of a sentence do
/// not. Each correction is listed once, in text order.
pub(crate) fn corrections(before: &str, after: &str) -> Vec<Correction> {
    let old = words(before);
    let new = words(after);
    if old.len() > MAX_TEXT_WORDS || new.len() > MAX_TEXT_WORDS {
        return Vec::new();
    }
    let mut found: Vec<Correction> = Vec::new();
    for (removed, added) in replacements(&old, &new) {
        if removed.is_empty() || added.is_empty() {
            continue;
        }
        if removed.len() > MAX_WORDS || added.len() > MAX_WORDS {
            continue;
        }
        let heard = removed.join(" ");
        let spelling = added.join(" ");
        if is_correction(&heard, &spelling) && !found.iter().any(|c| c.spelling == spelling) {
            found.push(Correction { heard, spelling });
        }
    }
    found
}

/// The words of `text`, without the punctuation around them.
fn words(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c: char| ".,;:!?\"'()[]{}«»“”‘’…".contains(c)))
        .filter(|word| !word.is_empty())
        .collect()
}

/// The replaced runs of an alignment of `old` with `new` (longest common subsequence of equal
/// words): `(removed, added)` for each place where they differ.
fn replacements<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<(Vec<&'a str>, Vec<&'a str>)> {
    // lcs[i][j]: length of the longest common subsequence of old[i..] and new[j..].
    let mut lcs = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            lcs[i][j] = if old[i] == new[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut runs = Vec::new();
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            if !removed.is_empty() || !added.is_empty() {
                runs.push((std::mem::take(&mut removed), std::mem::take(&mut added)));
            }
            i += 1;
            j += 1;
        } else if j < new.len() && (i == old.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            added.push(new[j]);
            j += 1;
        } else {
            removed.push(old[i]);
            i += 1;
        }
    }
    if !removed.is_empty() || !added.is_empty() {
        runs.push((removed, added));
    }
    runs
}

fn is_correction(heard: &str, spelling: &str) -> bool {
    if heard == spelling || !spelling.chars().any(char::is_alphabetic) {
        return false;
    }
    let looks_like_a_term =
        |text: &str| text.chars().any(|c| c.is_uppercase() || c.is_ascii_digit());
    if !looks_like_a_term(spelling) || is_function_word(&spelling.to_lowercase()) {
        return false;
    }
    let squeeze = |text: &str| -> Vec<char> {
        text.chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .flat_map(char::to_lowercase)
            .collect()
    };
    let (heard_letters, spelled_letters) = (squeeze(heard), squeeze(spelling));
    if heard_letters == spelled_letters {
        // Only the case or spacing changed: a capital at the start of a sentence is not a term.
        return !same_but_first_capital(heard, spelling);
    }
    let longest = heard_letters.len().max(spelled_letters.len());
    edit_distance(&heard_letters, &spelled_letters) <= longest.div_ceil(3)
}

/// `spelling` is `heard` with only its first letter turned into a capital.
fn same_but_first_capital(heard: &str, spelling: &str) -> bool {
    let mut heard_chars = heard.chars();
    let mut spelled_chars = spelling.chars();
    match (heard_chars.next(), spelled_chars.next()) {
        (Some(h), Some(s)) => {
            s.is_uppercase()
                && h.to_uppercase().eq(s.to_uppercase())
                && heard_chars.eq(spelled_chars)
        }
        _ => false,
    }
}

/// Levenshtein distance between two letter sequences.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = previous[j] + usize::from(ca != cb);
            current[j + 1] = substitute.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(before: &str, after: &str) -> Vec<(String, String)> {
        corrections(before, after)
            .into_iter()
            .map(|c| (c.heard, c.spelling))
            .collect()
    }

    fn pair(heard: &str, spelling: &str) -> (String, String) {
        (heard.to_string(), spelling.to_string())
    }

    #[test]
    fn a_misheard_term_is_noticed_where_it_was_corrected() {
        assert_eq!(
            pairs(
                "Fine-tune Laura on the rope benchmark.",
                "Fine-tune LoRA on the RoPE benchmark."
            ),
            vec![pair("Laura", "LoRA"), pair("rope", "RoPE")]
        );
        assert_eq!(
            pairs(
                "try flash attention with pie torch 2",
                "try FlashAttention with PyTorch 2"
            ),
            vec![
                pair("flash attention", "FlashAttention"),
                pair("pie torch", "PyTorch")
            ]
        );
        assert_eq!(pairs("Ask Lara", "Ask Laura"), vec![pair("Lara", "Laura")]);
        assert_eq!(
            pairs("Lars über die Läufe", "Lars über die LÄUFE-2"),
            vec![pair("Läufe", "LÄUFE-2")]
        );
    }

    #[test]
    fn rewording_dates_and_plain_words_are_not_spellings() {
        for (before, after) in [
            ("Call Laura tomorrow", "Call Laura tomorrow"),
            ("Review the draft on Friday", "Review the draft on Monday"),
            ("their results", "there results"),
            ("the plan for 3 runs", "the plan for 4 runs"),
            ("send it", "Send it"),
            ("the draft", "The draft"),
            (
                "check the logs",
                "check the logs and the metrics for the run",
            ),
            (
                "write the related work section",
                "Write Section 2 about Transformers",
            ),
            ("Lora", "Die"),
            ("", "LoRA"),
            ("LoRA", ""),
        ] {
            assert_eq!(pairs(before, after), vec![], "{before:?} -> {after:?}");
        }
    }

    #[test]
    fn each_spelling_is_offered_once_and_long_texts_are_not_compared() {
        assert_eq!(
            pairs("Laura and Laura again", "LoRA and LoRA again"),
            vec![pair("Laura", "LoRA")]
        );
        let long_before = "word ".repeat(MAX_TEXT_WORDS + 1) + "Laura";
        let long_after = "word ".repeat(MAX_TEXT_WORDS + 1) + "LoRA";
        assert_eq!(pairs(&long_before, &long_after), vec![]);
    }
}
